//! How an application changes the machine it runs on: running programs,
//! starting background processes, the crontab, systemd units and services,
//! files and their permissions in the server's own directories, and reading
//! what the machine is.
//!
//! ```ignore
//! let result = executor.run(&Command::new("rsync").args(["-a", "--", &from, &to])).await?;
//! services.restart("nginx").await?;                     // if system.services allows it
//! cron.install(&schedule_run_job(&base, &binary, None)?).await?;
//! ```
//!
//! Linux-first, and every part is **deny by default, audited, and never a
//! shell unless one was asked for by name**. Services, cron and systemd refuse
//! on Windows rather than pretend; commands and processes work there.
//!
//! **It is not an interface.** Nothing here knows who is asking. A module that
//! offers an operation to people authorizes them first ([`authorize`], with a
//! [`SystemCapability`]), then calls these managers. The console asks for no
//! identity: its user has a shell. The configured policies and the audit apply
//! to it all the same.

mod audit;
mod capability;
mod command;
mod cron;
mod error;
mod executor;
mod filesystem;
mod info;
mod permission;
mod service;
mod systemd;

use std::time::Duration;

use lynx_core::{Config, Error, Result};

pub use audit::{Audit, AuditRecord, Outcome, SYSTEM_AUDIT};
pub use capability::{SystemCapability, SystemOperation, authorize};
pub use command::{Command, CommandPolicy, CommandResult, REFUSED_SHELL_ENVIRONMENT, Rule, SHELLS};
pub use cron::{CronChange, CronJob, CronManager, CronTable, SCHEDULE_RUN, owner_for, quote, schedule_run_job};
pub use error::{SystemError, SystemResult};
pub use executor::{
    DEFAULT_GRACE, DEFAULT_HTTP_TIMEOUT, DEFAULT_MAX_CONCURRENT, DEFAULT_MAX_OUTPUT, DEFAULT_TIMEOUT, Executor,
    ExecutorSettings, INHERITED_ENVIRONMENT, INHERITED_ON_WINDOWS, Process, locate,
};
pub use filesystem::{FileInfo, FileKind, FilesystemPolicy, SystemFilesystem};
pub use info::{Disk, Memory, SystemInfo, disk_space};
pub use permission::PermissionManager;
pub use service::{ServiceAction, ServiceManager, ServicePolicy, ServiceStatus, service_unit};
pub use systemd::{
    DIRECTORY as SYSTEMD_DIRECTORY, Installed, MAX_JOBS, MAX_TIME, RUNTIME_DIRECTORY as SYSTEMD_RUNTIME_DIRECTORY,
    Removed, SystemdManager, SystemdUnits, UnitFile,
};

/// The `system` settings (`config/system.toml`), read once and checked at
/// boot: a wrong type, a timeout of zero, an action that does not exist, a
/// relative path in the allowlist, and boot stops naming the key.
///
/// **Every default is the cautious one**: shell scripts off, no service
/// change allowed, the audit log on. `system.commands.allowed` and
/// `.scripts`, when either is there, even empty, are an allowlist of exact
/// paths; when neither is, any program on `PATH` may run.
#[derive(Clone, Debug)]
pub struct SystemSettings {
    pub executor: ExecutorSettings,
    pub services: ServicePolicy,
    /// `system.cron.enabled`.
    pub cron: bool,
    /// `system.cron.owner`: who the crontab block and unit names belong to;
    /// `None` derives one from the application's folder.
    pub owner: Option<String>,
    /// `system.audit.enabled`: false keeps records out of the `audit` log
    /// channel. The `system.audit` hook still fires.
    pub audit: bool,
    /// `system.filesystem.read` and `.write`: the directories
    /// [`SystemFilesystem`] and [`PermissionManager`] may touch. None unless
    /// listed.
    pub filesystem: FilesystemPolicy,
    /// `system.permissions.owners` and `.groups`: who files may be given to.
    pub owners: Vec<String>,
    pub groups: Vec<String>,
}

impl SystemSettings {
    pub fn from_config(config: &Config) -> Result<Self> {
        let timeout = match config.get("system.execution.default_timeout") {
            None => DEFAULT_TIMEOUT,
            Some(value) => value
                .as_f64()
                .filter(|s| s.is_finite() && *s > 0.0)
                .map(Duration::from_secs_f64)
                .ok_or_else(|| wrong("system.execution.default_timeout", "a number of seconds above zero"))?,
        };
        let executor = ExecutorSettings {
            enabled: boolean(config, "system.enabled", true)?,
            timeout,
            max_output: count(config, "system.execution.max_output", DEFAULT_MAX_OUTPUT)?,
            max_concurrent: Some(count(
                config,
                "system.execution.max_concurrent",
                DEFAULT_MAX_CONCURRENT,
            )?),
            shell: boolean(config, "system.shell.enabled", false)?,
            bash: text(config, "system.shell.binary")?.unwrap_or_else(|| "bash".into()),
            policy: policy(config)?,
            http_timeout: match config.get("system.execution.http_timeout") {
                None => Some(DEFAULT_HTTP_TIMEOUT),
                Some(value) => match value.as_f64().filter(|s| s.is_finite() && *s >= 0.0) {
                    Some(0.0) => None,
                    Some(seconds) => Some(Duration::from_secs_f64(seconds)),
                    None => {
                        return Err(wrong(
                            "system.execution.http_timeout",
                            "a number of seconds, or 0 for no cap",
                        ));
                    }
                },
            },
            grace: match config.get("system.execution.grace") {
                None => DEFAULT_GRACE,
                Some(value) => value
                    .as_f64()
                    .filter(|s| s.is_finite() && (0.0..=60.0).contains(s))
                    .map(Duration::from_secs_f64)
                    .ok_or_else(|| wrong("system.execution.grace", "a number of seconds from 0 to 60"))?,
            },
        };
        executor.check().map_err(|e| Error::boot(e.to_string()))?;
        let owner = text(config, "system.cron.owner")?.filter(|o| !o.is_empty());
        Ok(Self {
            executor,
            services: services(config)?,
            cron: boolean(config, "system.cron.enabled", true)?,
            owner,
            audit: boolean(config, "system.audit.enabled", true)?,
            filesystem: filesystem(config)?,
            owners: names(config, "system.permissions.owners")?,
            groups: names(config, "system.permissions.groups")?,
        })
    }
}

fn wrong(key: &str, expected: &str) -> Error {
    Error::boot(format!("{key} must be {expected}"))
}

fn boolean(config: &Config, key: &str, default: bool) -> Result<bool> {
    match config.get(key) {
        None => Ok(default),
        Some(value) => value.as_bool().ok_or_else(|| wrong(key, "true or false")),
    }
}

fn count(config: &Config, key: &str, default: usize) -> Result<usize> {
    match config.get(key) {
        None => Ok(default),
        Some(value) => value
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n >= 1)
            .ok_or_else(|| wrong(key, "a whole number, at least 1")),
    }
}

fn text(config: &Config, key: &str) -> Result<Option<String>> {
    match config.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| wrong(key, "a string")),
    }
}

fn paths(config: &Config, key: &str) -> Result<Option<Vec<String>>> {
    let Some(value) = config.get(key) else {
        return Ok(None);
    };
    let expected = || wrong(key, "a list of absolute paths");
    let items = value.as_array().ok_or_else(expected)?;
    let paths: Option<Vec<String>> = items.iter().map(|v| v.as_str().map(str::to_owned)).collect();
    paths.map(Some).ok_or_else(expected)
}

fn policy(config: &Config) -> Result<Option<CommandPolicy>> {
    let allowed = paths(config, "system.commands.allowed")?;
    let scripts = paths(config, "system.commands.scripts")?;
    if allowed.is_none() && scripts.is_none() {
        return Ok(None);
    }
    let mut policy = CommandPolicy::allowlist();
    for path in allowed.unwrap_or_default() {
        policy = policy
            .program(path)
            .map_err(|_| wrong("system.commands.allowed", "a list of absolute paths"))?;
    }
    for path in scripts.unwrap_or_default() {
        policy = policy
            .script(path)
            .map_err(|_| wrong("system.commands.scripts", "a list of absolute paths"))?;
    }
    Ok(Some(policy))
}

fn services(config: &Config) -> Result<ServicePolicy> {
    let mut policy = ServicePolicy::none();
    let Some(value) = config.get("system.services") else {
        return Ok(policy);
    };
    let table = value
        .as_object()
        .ok_or_else(|| wrong("system.services", "a table of service name to a list of actions"))?;
    for (service, actions) in table {
        let key = format!("system.services.{service}");
        let expected = || wrong(&key, "a list of start, stop, restart, reload, enable, disable");
        let actions: Vec<ServiceAction> = actions
            .as_array()
            .ok_or_else(expected)?
            .iter()
            .map(|a| a.as_str().and_then(ServiceAction::parse))
            .collect::<Option<_>>()
            .ok_or_else(expected)?;
        policy = policy
            .allow(service, &actions)
            .map_err(|_| wrong(&key, "named for a service unit, such as nginx"))?;
    }
    Ok(policy)
}

fn filesystem(config: &Config) -> Result<FilesystemPolicy> {
    let mut policy = FilesystemPolicy::none();
    let expected = "a list of absolute directories, none of them a filesystem root";
    for root in paths(config, "system.filesystem.read")?.unwrap_or_default() {
        policy = policy
            .allow_read(&root)
            .map_err(|_| wrong("system.filesystem.read", expected))?;
    }
    for root in paths(config, "system.filesystem.write")?.unwrap_or_default() {
        policy = policy
            .allow_write(&root)
            .map_err(|_| wrong("system.filesystem.write", expected))?;
    }
    Ok(policy)
}

fn names(config: &Config, key: &str) -> Result<Vec<String>> {
    let Some(value) = config.get(key) else {
        return Ok(Vec::new());
    };
    let expected = || wrong(key, "a list of user or group names, such as www-data");
    let names: Vec<String> = value
        .as_array()
        .ok_or_else(expected)?
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect::<Option<_>>()
        .ok_or_else(expected)?;
    // The same check PermissionManager makes, so a wrong name stops the boot.
    PermissionManager::new(
        FilesystemPolicy::none(),
        names.iter().map(String::as_str),
        Vec::<String>::new(),
    )
    .map_err(|_| expected())?;
    Ok(names)
}
