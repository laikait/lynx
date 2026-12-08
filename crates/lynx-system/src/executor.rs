use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;

use crate::audit::{Audit, Outcome};
use crate::command::{Command, CommandPolicy, CommandResult, Kind, base_name};
use crate::error::{SystemError, SystemResult, failed, invalid, refused};

/// 60 seconds, for a command that names no timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// 1 MiB per stream, for a command that names no limit.
pub const DEFAULT_MAX_OUTPUT: usize = 1 << 20;
/// Commands running at once in this process, unless configured.
pub const DEFAULT_MAX_CONCURRENT: usize = 16;
/// The longest a command may run inside a web request, unless configured.
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a process asked to stop has before it is killed.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(1);
/// What a command with no environment of its own is given from this process.
pub const INHERITED_ENVIRONMENT: [&str; 6] = ["PATH", "HOME", "LANG", "LC_ALL", "TZ", "TMPDIR"];
/// Without these a Windows program cannot find its own libraries or temporary folder.
pub const INHERITED_ON_WINDOWS: [&str; 5] = ["SYSTEMROOT", "WINDIR", "PATHEXT", "TEMP", "TMP"];

const CHUNK: usize = 64 * 1024;

/// How an [`Executor`] runs what it is given; `system.*` in the configuration.
#[derive(Clone, Debug)]
pub struct ExecutorSettings {
    /// `system.enabled`: false refuses every command.
    pub enabled: bool,
    pub timeout: Duration,
    pub max_output: usize,
    /// `None` is no limit.
    pub max_concurrent: Option<usize>,
    /// `system.shell.enabled`: whether [`Command::bash`] runs at all.
    pub shell: bool,
    /// `system.shell.binary`: "bash" on PATH, or an absolute path to a bash.
    pub bash: String,
    /// `None`, when `system.commands` names no list, is no allowlist at all.
    pub policy: Option<CommandPolicy>,
    /// `system.execution.http_timeout`: the longest any command may run inside a
    /// web request, whatever it asks for. `None` is no cap.
    pub http_timeout: Option<Duration>,
    /// `system.execution.grace`: how long a process asked to stop (SIGTERM) has
    /// before it is killed. Zero kills at once.
    pub grace: Duration,
}

impl Default for ExecutorSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            timeout: DEFAULT_TIMEOUT,
            max_output: DEFAULT_MAX_OUTPUT,
            max_concurrent: Some(DEFAULT_MAX_CONCURRENT),
            shell: false,
            bash: "bash".into(),
            policy: None,
            http_timeout: Some(DEFAULT_HTTP_TIMEOUT),
            grace: DEFAULT_GRACE,
        }
    }
}

impl ExecutorSettings {
    pub(crate) fn check(&self) -> SystemResult<()> {
        if self.timeout.is_zero() {
            return Err(invalid("system.execution.default_timeout is above zero seconds"));
        }
        if self.max_output == 0 {
            return Err(invalid("system.execution.max_output is at least one byte"));
        }
        if self.http_timeout.is_some_and(|t| t.is_zero()) {
            return Err(invalid(
                "system.execution.http_timeout is above zero seconds, or absent for no cap",
            ));
        }
        if self.max_concurrent == Some(0) {
            return Err(invalid("system.execution.max_concurrent is at least 1"));
        }
        check_bash(&self.bash)
    }
}

/// A bash, by name or by absolute path, and nothing else: [`Command::bash`]
/// passes bash's own options, which another shell would read differently.
fn check_bash(bash: &str) -> SystemResult<()> {
    let name = base_name(bash).to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    let path = bash.contains('/') || bash.contains('\\');
    let good = name == "bash"
        && !bash.contains('\0')
        && (if path {
            Path::new(bash).is_absolute()
        } else {
            bash == "bash"
        });
    match good {
        true => Ok(()),
        false => Err(invalid("system.shell.binary is \"bash\" or an absolute path to bash")),
    }
}

/// Exactly what a process is started with, decided before it is.
struct Prepared {
    argv: Vec<OsString>,
    directory: Option<PathBuf>,
    environment: Vec<(String, String)>,
    stdin: Option<Vec<u8>>,
    timeout: Duration,
    grace: Duration,
    limit: usize,
}

/// Runs commands: [`run`](Self::run) waits for one, [`start`](Self::start)
/// starts one and hands it back.
///
/// **Throws only when nothing ran.** A refused, invalid or missing program is
/// a [`SystemError`]; a process that started always produces a
/// [`CommandResult`], a non-zero exit, a signal and a timeout included.
///
/// **The program is found before anything starts**, on the `PATH` the child
/// will have, so "not found" means not found. On Windows a `.bat` or `.cmd`
/// file is refused: Windows runs those through cmd.exe, which reads the
/// arguments as shell syntax.
///
/// **A timeout stops the process**: it is asked to (SIGTERM), given the grace
/// period, then killed. The output it wrote so far is kept. Inside a web
/// request no command runs longer than `http_timeout`, whatever it asks for.
/// Each stream keeps at most the output limit from its start; the rest is read
/// and dropped, so a noisy process is never blocked by a full pipe.
///
/// Every run and every refusal is audited (`system.command.started`,
/// `.completed`, `.failed`, `.timeout`, `.refused`).
pub struct Executor {
    settings: ExecutorSettings,
    slots: Option<Arc<Semaphore>>,
    audit: Audit,
}

impl Executor {
    pub fn new(settings: ExecutorSettings, audit: Audit) -> SystemResult<Self> {
        settings.check()?;
        let slots = settings.max_concurrent.map(|n| Arc::new(Semaphore::new(n)));
        Ok(Self { settings, slots, audit })
    }

    pub fn settings(&self) -> &ExecutorSettings {
        &self.settings
    }

    /// Where this records: the managers built on it record there too.
    pub fn audit(&self) -> &Audit {
        &self.audit
    }

    /// Runs it and waits.
    pub async fn run(&self, command: &Command) -> SystemResult<CommandResult> {
        let described = command.describe();
        let program = command.program_label();
        let (prepared, slot) = self.admit(command, "system.command.refused").await?;
        self.audit
            .record(
                "system.command.started",
                Outcome::Started,
                Some(&program),
                described.clone(),
            )
            .await;
        let started = Instant::now();
        let result = match spawn(&prepared) {
            Ok(child) => finish(child, &prepared, started).await,
            Err(error) => Err(error),
        };
        drop(slot);
        let result = result?;
        let (event, outcome) = match (result.timed_out, result.successful()) {
            (true, _) => ("system.command.timeout", Outcome::Failed),
            (false, true) => ("system.command.completed", Outcome::Succeeded),
            (false, false) => ("system.command.failed", Outcome::Failed),
        };
        let mut context = described;
        context.insert("exit_code".into(), result.exit_code.into());
        context.insert("duration_ms".into(), millis(result.duration).into());
        context.insert("truncated".into(), result.truncated.into());
        self.audit.record(event, outcome, Some(&program), context).await;
        Ok(result)
    }

    /// Starts it and returns at once. **Dropping a running [`Process`] kills
    /// it**, so nothing is left behind by code that forgot one. Its output is
    /// collected as it comes, up to the limit; its timeout is enforced whenever
    /// it is looked at, and by [`Process::wait`].
    ///
    /// This is not a supervisor: work that must outlive its caller belongs on
    /// the queue.
    pub async fn start(&self, command: &Command) -> SystemResult<Process> {
        let described = command.describe();
        let program = command.program_label();
        let (prepared, slot) = self.admit(command, "system.process.refused").await?;
        let mut child = spawn(&prepared)?;
        let pid = child.id();
        let stdout = Arc::new(Mutex::new(Captured::default()));
        let stderr = Arc::new(Mutex::new(Captured::default()));
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            readers.push(tokio::spawn(collect(out, stdout.clone(), prepared.limit)));
        }
        if let Some(err) = child.stderr.take() {
            readers.push(tokio::spawn(collect(err, stderr.clone(), prepared.limit)));
        }
        if let (Some(mut input), Some(bytes)) = (child.stdin.take(), prepared.stdin.clone()) {
            readers.push(tokio::spawn(async move {
                // A process that closes its input early has read what it wants.
                let _ = input.write_all(&bytes).await;
            }));
        }
        let mut context = described.clone();
        context.insert("pid".into(), pid.into());
        self.audit
            .record("system.process.started", Outcome::Started, Some(&program), context)
            .await;
        Ok(Process {
            child,
            pid,
            started: Instant::now(),
            timeout: prepared.timeout,
            grace: prepared.grace,
            stdout,
            stderr,
            readers,
            ended: None,
            audit: self.audit.clone(),
            described,
            program,
            _slot: slot,
        })
    }

    async fn admit(&self, command: &Command, refusal: &str) -> SystemResult<(Prepared, Option<OwnedSemaphorePermit>)> {
        let admitted = self.prepare(command).and_then(|prepared| {
            let slot = match &self.slots {
                None => None,
                Some(slots) => Some(slots.clone().try_acquire_owned().map_err(|_| {
                    refused(format!(
                        "{} commands are running already (system.execution.max_concurrent)",
                        self.settings.max_concurrent.unwrap_or_default()
                    ))
                })?),
            };
            Ok((prepared, slot))
        });
        if let Err(SystemError::Refused(_) | SystemError::Disabled) = &admitted {
            self.audit
                .record(
                    refusal,
                    Outcome::Refused,
                    Some(&command.program_label()),
                    command.describe(),
                )
                .await;
        }
        admitted
    }

    fn prepare(&self, command: &Command) -> SystemResult<Prepared> {
        if !self.settings.enabled {
            return Err(SystemError::Disabled);
        }
        command.check()?;
        let environment = environment_for(command);
        let mut argv: Vec<OsString> = Vec::new();
        let program: PathBuf = match &command.kind {
            Kind::Program(program) => {
                let found = resolve(program, &environment)?;
                argv.push(found.clone().into_os_string());
                found
            }
            Kind::Bash(script) => {
                if !self.settings.shell {
                    return Err(refused("shell scripts are switched off (system.shell.enabled)"));
                }
                if !script.is_file() {
                    return Err(SystemError::NotFound("the script is not a file".into()));
                }
                let bash = resolve(&self.settings.bash, &environment)?;
                argv.extend([
                    bash.into_os_string(),
                    "--noprofile".into(),
                    "--norc".into(),
                    "--".into(),
                ]);
                argv.push(script.clone().into_os_string());
                script.clone()
            }
        };
        argv.extend(command.arguments.iter().map(OsString::from));
        if let Some(directory) = &command.directory
            && !directory.is_dir()
        {
            return Err(SystemError::NotFound(format!(
                "the working directory {} is not there",
                directory.display()
            )));
        }
        if let Some(policy) = &self.settings.policy {
            policy.check(
                command.is_script(),
                &program,
                &command.arguments,
                command.directory.as_deref(),
                command.environment_names(),
            )?;
        }
        Ok(Prepared {
            argv,
            directory: command.directory.clone(),
            environment,
            stdin: command.stdin.clone(),
            timeout: self.timeout_for(command),
            grace: self.settings.grace,
            limit: command.max_output.unwrap_or(self.settings.max_output),
        })
    }
}

impl Executor {
    // A visitor is waiting for a command run inside a web request: work that
    // takes longer belongs on the queue.
    fn timeout_for(&self, command: &Command) -> Duration {
        let asked = command.timeout.unwrap_or(self.settings.timeout);
        match self.settings.http_timeout {
            Some(cap) if lynx_core::in_web_request() => asked.min(cap),
            _ => asked,
        }
    }
}

// Where `kill` is on a Unix system, so that PATH cannot choose another.
const KILL: [&str; 2] = ["/bin/kill", "/usr/bin/kill"];

// Asks a process to stop with SIGTERM. Without a `kill` program, or on
// Windows, which has no such signal, it cannot be asked.
async fn ask_to_stop(pid: Option<u32>) -> bool {
    let Some(pid) = pid.filter(|_| cfg!(unix)) else {
        return false;
    };
    let Some(kill) = KILL.iter().find(|path| Path::new(path).is_file()) else {
        return false;
    };
    tokio::process::Command::new(kill)
        .args(["-TERM", &pid.to_string()])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .is_ok_and(|status| status.success())
}

// Asks, waits up to `grace`, then kills, and returns once it is gone. Only the
// process itself is stopped: what it started of its own is not.
async fn stop(child: &mut Child, grace: Duration) {
    if !grace.is_zero() && ask_to_stop(child.id()).await && tokio::time::timeout(grace, child.wait()).await.is_ok() {
        return;
    }
    let _ = child.kill().await;
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn environment_for(command: &Command) -> Vec<(String, String)> {
    if let Some(given) = &command.environment {
        return given.clone();
    }
    inherited()
}

fn inherited() -> Vec<(String, String)> {
    let windows: &[&str] = if cfg!(windows) { &INHERITED_ON_WINDOWS } else { &[] };
    INHERITED_ENVIRONMENT
        .iter()
        .chain(windows)
        .filter_map(|name| std::env::var(name).ok().map(|value| ((*name).to_owned(), value)))
        .collect()
}

/// Where a bare program name would be found for a command with the default
/// environment, or `None`, including for a name no command would accept.
pub fn locate(name: &str) -> Option<PathBuf> {
    if name.contains(['/', '\\']) || Command::new(name).check().is_err() {
        return None;
    }
    search(name, &inherited())
}

fn resolve(program: &str, environment: &[(String, String)]) -> SystemResult<PathBuf> {
    let found = if program.contains(['/', '\\']) {
        let path = PathBuf::from(program);
        match runnable(&path) {
            true => path,
            false => return Err(SystemError::NotFound("the program is not there".into())),
        }
    } else {
        search(program, environment).ok_or_else(|| SystemError::NotFound(format!("{program} is not on PATH")))?
    };
    if cfg!(windows) && is_batch(&found) {
        return Err(refused(
            "a .bat or .cmd file runs through cmd.exe, which reads its arguments as shell syntax",
        ));
    }
    Ok(found)
}

fn is_batch(path: &Path) -> bool {
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
    extension.eq_ignore_ascii_case("bat") || extension.eq_ignore_ascii_case("cmd")
}

fn variable<'a>(environment: &'a [(String, String)], name: &str) -> Option<&'a str> {
    environment
        .iter()
        .find(|(key, _)| {
            if cfg!(windows) {
                key.eq_ignore_ascii_case(name)
            } else {
                key == name
            }
        })
        .map(|(_, value)| value.as_str())
}

fn search(name: &str, environment: &[(String, String)]) -> Option<PathBuf> {
    let mut extensions = vec![String::new()];
    if cfg!(windows) {
        let pathext = variable(environment, "PATHEXT").unwrap_or(".COM;.EXE;.BAT;.CMD");
        extensions.extend(pathext.split(';').filter(|e| !e.is_empty()).map(str::to_owned));
    }
    let path = variable(environment, "PATH")?;
    for directory in std::env::split_paths(path) {
        if directory.as_os_str().is_empty() || !directory.is_absolute() {
            continue;
        }
        for extension in &extensions {
            let candidate = directory.join(format!("{name}{extension}"));
            if runnable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(unix)]
fn runnable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn runnable(path: &Path) -> bool {
    path.is_file()
}

fn spawn(prepared: &Prepared) -> SystemResult<Child> {
    let (program, arguments) = prepared.argv.split_first().ok_or_else(|| invalid("nothing to run"))?;
    let mut process = tokio::process::Command::new(program);
    process
        .args(arguments)
        .env_clear()
        .envs(prepared.environment.iter().map(|(k, v)| (k, v)))
        .stdin(if prepared.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(directory) = &prepared.directory {
        process.current_dir(directory);
    }
    process
        .spawn()
        .map_err(|e| failed(format!("the process could not be started: {}", e.kind())))
}

async fn finish(mut child: Child, prepared: &Prepared, started: Instant) -> SystemResult<CommandResult> {
    let stdout = Arc::new(Mutex::new(Captured::default()));
    let stderr = Arc::new(Mutex::new(Captured::default()));
    let mut readers = Vec::new();
    if let Some(out) = child.stdout.take() {
        readers.push(tokio::spawn(collect(out, stdout.clone(), prepared.limit)));
    }
    if let Some(err) = child.stderr.take() {
        readers.push(tokio::spawn(collect(err, stderr.clone(), prepared.limit)));
    }
    if let (Some(mut input), Some(bytes)) = (child.stdin.take(), prepared.stdin.clone()) {
        readers.push(tokio::spawn(async move {
            let _ = input.write_all(&bytes).await;
        }));
    }
    let (exit_code, timed_out) = match tokio::time::timeout(prepared.timeout, child.wait()).await {
        Ok(status) => (
            status
                .map_err(|e| failed(format!("waiting for the process failed: {e}")))?
                .code(),
            false,
        ),
        Err(_) => {
            stop(&mut child, prepared.grace).await;
            (None, true)
        }
    };
    let duration = started.elapsed();
    drain(readers).await;
    Ok(result(exit_code, timed_out, duration, &stdout, &stderr))
}

// What is left once the process is gone. A child of its own still holding a
// pipe open cannot keep this waiting long.
async fn drain(readers: Vec<JoinHandle<()>>) {
    for reader in readers {
        let abort = reader.abort_handle();
        if tokio::time::timeout(Duration::from_millis(500), reader).await.is_err() {
            abort.abort();
        }
    }
}

fn result(
    exit_code: Option<i32>,
    timed_out: bool,
    duration: Duration,
    stdout: &Mutex<Captured>,
    stderr: &Mutex<Captured>,
) -> CommandResult {
    let stdout = std::mem::take(&mut *stdout.lock().unwrap_or_else(|e| e.into_inner()));
    let stderr = std::mem::take(&mut *stderr.lock().unwrap_or_else(|e| e.into_inner()));
    CommandResult {
        // 0-255, as POSIX reports; a Windows crash code far above that says
        // "it did not exit normally" as clearly as a signal does.
        exit_code: exit_code.filter(|c| (0..=255).contains(c) && !timed_out),
        truncated: stdout.truncated || stderr.truncated,
        stdout: stdout.bytes,
        stderr: stderr.bytes,
        duration,
        timed_out,
    }
}

#[derive(Default)]
struct Captured {
    bytes: Vec<u8>,
    truncated: bool,
}

async fn collect(mut stream: impl AsyncRead + Unpin, into: Arc<Mutex<Captured>>, limit: usize) {
    let mut chunk = vec![0; CHUNK];
    loop {
        let read = match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        let mut captured = into.lock().unwrap_or_else(|e| e.into_inner());
        let room = limit.saturating_sub(captured.bytes.len());
        if read > room {
            captured.truncated = true;
        }
        captured.bytes.extend_from_slice(&chunk[..read.min(room)]);
    }
}

/// A process [`Executor::start`] started. Dropping it while it runs kills it.
pub struct Process {
    child: Child,
    pid: Option<u32>,
    started: Instant,
    timeout: Duration,
    grace: Duration,
    stdout: Arc<Mutex<Captured>>,
    stderr: Arc<Mutex<Captured>>,
    readers: Vec<JoinHandle<()>>,
    // (exit code, timed out, stopped, duration), once it is known to be gone.
    ended: Option<(Option<i32>, bool, bool, Duration)>,
    audit: Audit,
    described: serde_json::Map<String, serde_json::Value>,
    program: String,
    _slot: Option<OwnedSemaphorePermit>,
}

impl Process {
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Whether it still runs. One past its timeout is killed here.
    pub fn is_running(&mut self) -> bool {
        self.observe();
        self.ended.is_none()
    }

    /// Stops it, if it still runs: asks (SIGTERM), waits the grace period,
    /// then kills it.
    pub async fn terminate(&mut self) {
        self.observe();
        if self.ended.is_none() {
            stop(&mut self.child, self.grace).await;
            self.end(None, false, true);
        }
    }

    /// Waits for it to end, or for its timeout, and returns what it did.
    pub async fn wait(mut self) -> SystemResult<CommandResult> {
        if self.ended.is_none() {
            let left = self.timeout.saturating_sub(self.started.elapsed());
            match tokio::time::timeout(left, self.child.wait()).await {
                Ok(status) => {
                    let status = status.map_err(|e| failed(format!("waiting for the process failed: {e}")))?;
                    self.end(status.code(), false, false);
                }
                Err(_) => {
                    stop(&mut self.child, self.grace).await;
                    self.end(None, true, false);
                }
            }
        }
        drain(std::mem::take(&mut self.readers)).await;
        let (exit_code, timed_out, _, duration) = self.ended.unwrap_or_default();
        Ok(result(exit_code, timed_out, duration, &self.stdout, &self.stderr))
    }

    fn observe(&mut self) {
        if self.ended.is_some() {
            return;
        }
        match self.child.try_wait() {
            Ok(Some(status)) => self.end(status.code(), false, false),
            Ok(None) if self.started.elapsed() >= self.timeout => {
                let _ = self.child.start_kill();
                self.end(None, true, false);
            }
            Ok(None) => {}
            Err(_) => self.end(None, false, false),
        }
    }

    fn end(&mut self, code: Option<i32>, timed_out: bool, stopped: bool) {
        let duration = self.started.elapsed();
        self.ended = Some((code, timed_out, stopped, duration));
        let code = code.filter(|c| (0..=255).contains(c) && !timed_out && !stopped);
        let event = match (timed_out, stopped) {
            (true, _) => "system.process.timeout",
            (false, true) => "system.process.terminated",
            (false, false) => "system.process.finished",
        };
        let outcome = if code == Some(0) {
            Outcome::Succeeded
        } else {
            Outcome::Failed
        };
        let mut context = self.described.clone();
        context.insert("pid".into(), self.pid.into());
        context.insert("exit_code".into(), code.into());
        context.insert("duration_ms".into(), millis(duration).into());
        self.audit.record_detached(event, outcome, Some(&self.program), context);
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.observe();
        if self.ended.is_none() {
            // kill_on_drop would too; this also says so.
            let _ = self.child.start_kill();
            self.end(None, false, true);
        }
    }
}
