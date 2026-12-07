use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

use crate::error::{SystemError, SystemResult, invalid, refused};

/// Programs whose job is to read their arguments as shell source.
pub const SHELLS: [&str; 14] = [
    "sh",
    "bash",
    "dash",
    "ash",
    "ksh",
    "mksh",
    "zsh",
    "csh",
    "tcsh",
    "fish",
    "busybox",
    "cmd",
    "powershell",
    "pwsh",
];

/// Variables bash acts on before a script's first line.
pub const REFUSED_SHELL_ENVIRONMENT: [&str; 6] = ["BASH_ENV", "ENV", "SHELLOPTS", "BASHOPTS", "PS4", "BASH_XTRACEFD"];

static PROGRAM_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9._+-]*$").expect("a valid pattern"));
static VARIABLE_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").expect("a valid pattern"));

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    Program(String),
    Bash(PathBuf),
}

/// One program to run, with its arguments kept apart from it.
///
/// ```ignore
/// Command::new("systemctl").args(["restart", "nginx"]);
/// Command::new("/usr/bin/rsync").args(["-a", "--", &from, &to]).timeout(Duration::from_secs(600));
/// Command::bash("/srv/app/scripts/backup.sh").arg(&database);   // when system.shell.enabled
/// ```
///
/// **There is no shell anywhere in this.** The program and each argument
/// reach the operating system as separate strings, so an argument holding
/// spaces, quotes, `;` or `$(...)` is still one argument that means exactly what
/// it says. There is no constructor taking a command line, and a shell is
/// refused as the program (`sh`, `bash`, `cmd`, `powershell`, ... by name, with
/// or without a path or `.exe`): a script runs through [`Command::bash`], which
/// makes the choice visible where it is made, and its arguments reach it as
/// `$1`, `$2`, ... rather than as source.
///
/// An argument that looks like an option is still an option to the program:
/// put `--` before values you did not write.
///
/// **The program is a bare name or an absolute path.** A bare name is found on
/// the `PATH` the child will have. A relative path is refused: it would depend
/// on the directory the process happens to be in.
///
/// **Unset means "the executor decides"** for the working directory, the
/// environment, the timeout and the output limit. There is no way to ask for
/// no timeout or unlimited output.
///
/// Everything is checked when it runs, before anything starts. Its `Debug`
/// shows the program and how many arguments, never their values.
#[derive(Clone, PartialEq, Eq)]
pub struct Command {
    pub(crate) kind: Kind,
    pub(crate) arguments: Vec<String>,
    pub(crate) directory: Option<PathBuf>,
    pub(crate) environment: Option<Vec<(String, String)>>,
    pub(crate) timeout: Option<Duration>,
    pub(crate) stdin: Option<Vec<u8>>,
    pub(crate) max_output: Option<usize>,
}

impl Command {
    /// A program: a name found on `PATH`, or an absolute path.
    pub fn new(program: impl Into<String>) -> Self {
        Self::with(Kind::Program(program.into()))
    }

    /// A script file, run as `bash --noprofile --norc -- <script> <arguments>`.
    /// Only when `system.shell.enabled` is on, and, with an allowlist, only the
    /// scripts in `system.commands.scripts`. There is no inline source: a
    /// pipeline belongs in a script, where it is reviewed as code. The script
    /// must quote its parameters (`"$1"`).
    pub fn bash(script: impl Into<PathBuf>) -> Self {
        Self::with(Kind::Bash(script.into()))
    }

    fn with(kind: Kind) -> Self {
        Self {
            kind,
            arguments: Vec::new(),
            directory: None,
            environment: None,
            timeout: None,
            stdin: None,
            max_output: None,
        }
    }

    pub fn arg(mut self, argument: impl Into<String>) -> Self {
        self.arguments.push(argument.into());
        self
    }

    pub fn args<I, S>(mut self, arguments: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.arguments.extend(arguments.into_iter().map(Into::into));
        self
    }

    /// Where it runs: an absolute folder.
    pub fn current_dir(mut self, directory: impl Into<PathBuf>) -> Self {
        self.directory = Some(directory.into());
        self
    }

    /// One variable of the process's whole environment. A command that sets
    /// none gets only `PATH`, `HOME`, `LANG`, `LC_ALL`, `TZ` and `TMPDIR` from
    /// this process (and, on Windows, what a program needs to start), never
    /// `APP_KEY`, a database password or anything else this process holds. One
    /// that sets any gets exactly what it sets.
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.environment
            .get_or_insert_with(Vec::new)
            .push((name.into(), value.into()));
        self
    }

    /// An environment with nothing in it at all, which `env` then adds to.
    pub fn env_clear(mut self) -> Self {
        self.environment = Some(Vec::new());
        self
    }

    /// How long it may run before it is killed; above zero.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Bytes written to its input, which is then closed.
    pub fn stdin(mut self, input: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(input.into());
        self
    }

    /// Bytes kept from the start of each of its output and error output; at
    /// least one.
    pub fn max_output(mut self, bytes: usize) -> Self {
        self.max_output = Some(bytes);
        self
    }

    /// The program, or the script for [`Command::bash`].
    pub fn program(&self) -> &str {
        match &self.kind {
            Kind::Program(program) => program,
            Kind::Bash(script) => script.to_str().unwrap_or(""),
        }
    }

    pub fn is_script(&self) -> bool {
        matches!(self.kind, Kind::Bash(_))
    }

    pub fn arguments(&self) -> &[String] {
        &self.arguments
    }

    pub fn directory(&self) -> Option<&Path> {
        self.directory.as_deref()
    }

    /// Whether it names an environment of its own.
    pub fn has_environment(&self) -> bool {
        self.environment.is_some()
    }

    /// The names of the variables it sets, without their values.
    pub fn environment_names(&self) -> Option<Vec<&str>> {
        let names = self.environment.as_ref()?;
        Some(names.iter().map(|(name, _)| name.as_str()).collect())
    }

    pub(crate) fn has_limits(&self) -> Option<&'static str> {
        if self.environment.is_some() {
            Some("environment")
        } else if self.stdin.is_some() {
            Some("input")
        } else if self.timeout.is_some() {
            Some("timeout")
        } else if self.max_output.is_some() {
            Some("output limit")
        } else {
            None
        }
    }

    /// Everything that can be told without the filesystem.
    pub(crate) fn check(&self) -> SystemResult<()> {
        match &self.kind {
            Kind::Program(program) => check_program(program)?,
            Kind::Bash(script) => {
                let text = script
                    .to_str()
                    .ok_or_else(|| invalid("the script's path is not valid UTF-8"))?;
                if text.contains('\0') || !script.is_absolute() {
                    return Err(invalid("a script is an absolute path to a file"));
                }
                for (name, _) in self.environment.iter().flatten() {
                    if REFUSED_SHELL_ENVIRONMENT.contains(&name.as_str()) || name.starts_with("BASH_FUNC_") {
                        return Err(invalid(format!(
                            "{name} is not passed to bash: it runs code before the script does"
                        )));
                    }
                }
            }
        }
        for (index, argument) in self.arguments.iter().enumerate() {
            if argument.contains('\0') {
                return Err(invalid(format!("argument {} contains a NUL byte", index + 1)));
            }
        }
        if let Some(directory) = &self.directory {
            let text = directory.to_str().unwrap_or("");
            if text.is_empty() || text.contains('\0') || !directory.is_absolute() {
                return Err(invalid("the working directory must be an absolute path"));
            }
        }
        for (name, value) in self.environment.iter().flatten() {
            if !VARIABLE_NAME.is_match(name) {
                let name = name.split('=').next().unwrap_or_default();
                return Err(invalid(format!("\"{name}\" is not an environment variable name")));
            }
            if value.contains('\0') {
                return Err(invalid(format!("environment variable {name} contains a NUL byte")));
            }
        }
        if self.timeout.is_some_and(|t| t.is_zero()) {
            return Err(invalid("a command's timeout is above zero"));
        }
        if self.max_output == Some(0) {
            return Err(invalid("a command's output limit is at least one byte"));
        }
        Ok(())
    }

    /// What an audit record may say: the program's name, how many arguments,
    /// which variables, where. A path's last part is kept only when it looks
    /// like a program name.
    pub(crate) fn describe(&self) -> serde_json::Map<String, serde_json::Value> {
        let program = self.program().replace('\\', "/");
        let program = program.rsplit('/').next().unwrap_or_default();
        let program = match PROGRAM_NAME.is_match(program) {
            true => program,
            false => "[path]",
        };
        let mut map = serde_json::Map::new();
        map.insert("program".into(), program.into());
        map.insert("shell".into(), self.is_script().into());
        map.insert("arguments".into(), self.arguments.len().into());
        map.insert(
            "environment".into(),
            self.environment_names().map(|n| n.join(",")).into(),
        );
        map.insert(
            "working_directory".into(),
            self.directory.as_ref().and_then(|d| d.to_str()).into(),
        );
        map
    }

    pub(crate) fn program_label(&self) -> String {
        self.describe()["program"].as_str().unwrap_or_default().to_owned()
    }
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Command")
            .field("program", &self.program())
            .field("script", &self.is_script())
            .field("arguments", &self.arguments.len())
            .field("directory", &self.directory)
            .field("environment", &self.environment_names())
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

fn check_program(program: &str) -> SystemResult<()> {
    if program.is_empty() {
        return Err(invalid("a command needs a program"));
    }
    if program.contains('\0') {
        return Err(invalid("the program contains a NUL byte"));
    }
    // Before the path is judged: "/bin/sh" is a shell wherever it is asked for.
    if is_shell(program) {
        return Err(refused(
            "a shell is not run as a program: use Command::bash with a script file",
        ));
    }
    if program.contains('/') || program.contains('\\') {
        if !Path::new(program).is_absolute() {
            return Err(invalid(
                "a program is a name on PATH or an absolute path, never a relative one",
            ));
        }
    } else if program.chars().any(char::is_whitespace) {
        let first = program.split_whitespace().next().unwrap_or_default();
        return Err(invalid(format!(
            "a program is one name: its arguments go in args(), as in Command::new(\"{first}\").args([...])"
        )));
    } else if !PROGRAM_NAME.is_match(program) {
        return Err(invalid("that is not a program name"));
    }
    Ok(())
}

/// "/bin/bash", "bash" and "C:\Windows\System32\cmd.exe" are all shells.
pub(crate) fn is_shell(program: &str) -> bool {
    let name = base_name(program).to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    SHELLS.contains(&name)
}

pub(crate) fn base_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// What one finished command did.
///
/// **A missing exit code is a state, not a zero.** A process ended by a signal
/// or by its timeout has none; reporting `-1` or `0` instead is how a killed
/// backup gets logged as a successful one.
///
/// **Output is kept, not judged**, up to the limit from its start, and
/// `truncated` says when anything was dropped.
#[derive(Clone, PartialEq, Eq)]
pub struct CommandResult {
    /// 0-255, or `None` when the process did not exit on its own.
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub duration: Duration,
    /// The executor stopped it for running too long.
    pub timed_out: bool,
    /// Output past the limit was dropped, from either stream.
    pub truncated: bool,
}

impl CommandResult {
    /// It exited, and with 0.
    pub fn successful(&self) -> bool {
        self.exit_code == Some(0)
    }

    pub fn failed(&self) -> bool {
        !self.successful()
    }

    /// Standard output as text, with anything that is not UTF-8 replaced.
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    /// This result if it succeeded; otherwise an error saying how it ended.
    /// The output is not in the message: it can hold anything.
    pub fn or_fail(self) -> SystemResult<Self> {
        match (self.successful(), self.timed_out, self.exit_code) {
            (true, ..) => Ok(self),
            (false, true, _) => Err(SystemError::Failed(format!(
                "the command was stopped after {:.1}s, its timeout",
                self.duration.as_secs_f64()
            ))),
            (false, false, Some(code)) => Err(SystemError::Failed(format!("the command exited with {code}"))),
            (false, false, None) => Err(SystemError::Failed("the command was ended by a signal".into())),
        }
    }
}

impl fmt::Debug for CommandResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandResult")
            .field("exit_code", &self.exit_code)
            .field("stdout", &self.stdout.len())
            .field("stderr", &self.stderr.len())
            .field("duration", &self.duration)
            .field("timed_out", &self.timed_out)
            .field("truncated", &self.truncated)
            .finish()
    }
}

/// What one allowed program or script may do beyond running.
#[derive(Clone, Default, Debug)]
pub struct Rule {
    arguments: Option<Regex>,
    directories: Option<Vec<PathBuf>>,
    environment: Option<Vec<String>>,
}

impl Rule {
    pub fn new() -> Self {
        Self::default()
    }

    /// A pattern every argument must match whole.
    pub fn arguments(mut self, pattern: &str) -> SystemResult<Self> {
        let whole = Regex::new(&format!("^(?:{pattern})$"))
            .map_err(|e| invalid(format!("the arguments pattern is not a regular expression: {e}")))?;
        self.arguments = Some(whole);
        Ok(self)
    }

    /// The exact folders it may run in; absolute.
    pub fn directories<I, P>(mut self, directories: I) -> SystemResult<Self>
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        let directories: Vec<PathBuf> = directories.into_iter().map(Into::into).collect();
        if let Some(relative) = directories.iter().find(|d| !d.is_absolute()) {
            return Err(invalid(format!("{} is not an absolute folder", relative.display())));
        }
        self.directories = Some(directories);
        Ok(self)
    }

    /// The variable names a command may set. One that sets none gets the
    /// executor's small default environment, which is always allowed.
    pub fn environment<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.environment = Some(names.into_iter().map(Into::into).collect());
        self
    }
}

/// The programs and scripts an executor may run, and nothing else.
///
/// ```ignore
/// CommandPolicy::allowlist()
///     .program("/usr/bin/rsync")?
///     .program_with("/usr/bin/tar", Rule::new().arguments(r"[A-Za-z0-9._/=-]+")?)?
///     .script("/srv/app/scripts/backup.sh")?
/// ```
///
/// **Exact matches, after resolving links.** A rule names an absolute path,
/// and a command matches when both resolve to the same file. Nothing is a
/// prefix of anything: allowing `/usr/bin/rsync` does not allow a directory's
/// programs or `/usr/bin/rsync-evil`.
///
/// **Scripts are their own list.** A [`Command::bash`] is checked against
/// `script`s, never against a `program` rule for bash: allowing bash would allow
/// every script on the machine.
#[derive(Clone, Default, Debug)]
pub struct CommandPolicy {
    programs: Vec<(PathBuf, Rule)>,
    scripts: Vec<(PathBuf, Rule)>,
}

impl CommandPolicy {
    /// Nothing allowed until something is.
    pub fn allowlist() -> Self {
        Self::default()
    }

    pub fn program(self, path: impl Into<PathBuf>) -> SystemResult<Self> {
        self.program_with(path, Rule::new())
    }

    pub fn program_with(mut self, path: impl Into<PathBuf>, rule: Rule) -> SystemResult<Self> {
        let path = absolute(path.into())?;
        self.programs.retain(|(p, _)| *p != path);
        self.programs.push((path, rule));
        Ok(self)
    }

    pub fn script(self, path: impl Into<PathBuf>) -> SystemResult<Self> {
        self.script_with(path, Rule::new())
    }

    pub fn script_with(mut self, path: impl Into<PathBuf>, rule: Rule) -> SystemResult<Self> {
        let path = absolute(path.into())?;
        self.scripts.retain(|(p, _)| *p != path);
        self.scripts.push((path, rule));
        Ok(self)
    }

    /// An error unless the prepared command is allowed. `program` is the
    /// resolved program, or the script.
    pub(crate) fn check(
        &self,
        script: bool,
        program: &Path,
        arguments: &[String],
        directory: Option<&Path>,
        environment: Option<Vec<&str>>,
    ) -> SystemResult<()> {
        let rules = if script { &self.scripts } else { &self.programs };
        let Some(rule) = find(rules, program) else {
            return Err(refused(match script {
                true => "that script is not in system.commands.scripts",
                false => "that program is not in system.commands.allowed",
            }));
        };
        if let Some(pattern) = &rule.arguments
            && let Some(index) = arguments.iter().position(|a| !pattern.is_match(a))
        {
            return Err(refused(format!(
                "argument {} is not one the allowlist accepts",
                index + 1
            )));
        }
        if let Some(directories) = &rule.directories {
            let allowed = directory.is_some_and(|d| directories.iter().any(|c| same(c, d)));
            if !allowed {
                return Err(refused("the allowlist does not let it run in that folder"));
            }
        }
        if let (Some(names), Some(given)) = (&rule.environment, environment)
            && let Some(name) = given.iter().find(|n| !names.iter().any(|a| a == *n))
        {
            return Err(refused(format!("the allowlist does not let it set {name}")));
        }
        Ok(())
    }
}

fn absolute(path: PathBuf) -> SystemResult<PathBuf> {
    match path.is_absolute() && !path.to_string_lossy().contains('\0') {
        true => Ok(path),
        false => Err(invalid("paths in the command allowlist are absolute")),
    }
}

fn find<'a>(rules: &'a [(PathBuf, Rule)], program: &Path) -> Option<&'a Rule> {
    let real = fold(&program.canonicalize().ok()?);
    rules
        .iter()
        .find(|(path, _)| path.canonicalize().is_ok_and(|p| fold(&p) == real))
        .map(|(_, rule)| rule)
}

fn same(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => fold(&a) == fold(&b),
        _ => false,
    }
}

fn fold(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    match cfg!(windows) {
        true => text.to_lowercase(),
        false => text,
    }
}
