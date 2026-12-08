use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::json;

use crate::audit::{Outcome, context};
use crate::error::{SystemError, SystemResult, failed, invalid};
use crate::service::ServiceManager;

/// Where unit files are installed.
pub const DIRECTORY: &str = "/etc/systemd/system";
/// There exactly when systemd is running: sd_booted()'s test.
pub const RUNTIME_DIRECTORY: &str = "/run/systemd/system";
/// What a worker does before it exits for systemd to start it again.
pub const MAX_JOBS: u32 = 1000;
pub const MAX_TIME: u32 = 3600;
/// In MB of resident memory, checked between jobs.
pub const MAX_MEMORY: u32 = 256;

static PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,99}$").expect("a valid pattern"));
static ACCOUNT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z_][a-z0-9_-]{0,31}$").expect("a valid pattern"));
static QUEUE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,64}$").expect("a valid pattern"));
static PLAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_@%+=:,./-]+$").expect("a valid pattern"));

/// One unit file: its name and what it holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitFile {
    pub name: String,
    pub contents: String,
}

/// The systemd units an application needs: queue workers and the scheduler.
///
/// ```text
/// shop-1a2b3c4d-worker@.service     one worker per queue: worker@default, worker@billing
/// shop-1a2b3c4d-scheduler.service   runs schedule:run once
/// shop-1a2b3c4d-scheduler.timer     ...every minute
/// ```
///
/// **The worker is a template** whose instance is the queue, so one file
/// serves every queue. `queue:work` exits after `--max-jobs` or `--max-time`
/// and `Restart=always` starts it again, which is how new code reaches a
/// worker after a deployment. Stopping one mid-job costs a retry, not the job.
///
/// **The timer replaces the cron line, never joins it**: with both, every
/// task runs twice. The same one-machine rule applies.
///
/// **The prefix is the crontab owner**, so two checkouts on one machine get
/// separate units, as they get separate crontab blocks.
#[derive(Clone, Debug)]
pub struct SystemdUnits {
    base: PathBuf,
    prefix: String,
    binary: PathBuf,
    user: String,
    group: Option<String>,
}

impl SystemdUnits {
    /// `binary` is the application's program and `base` its folder, both
    /// absolute; `user` is who the units run as, and `group` `None` for the
    /// user's own.
    pub fn new(base: &Path, prefix: &str, binary: &Path, user: &str, group: Option<&str>) -> SystemResult<Self> {
        if !base.is_absolute() {
            return Err(invalid("the application's folder must be an absolute path"));
        }
        if !binary.is_absolute() {
            return Err(invalid("the application's program must be an absolute path"));
        }
        if !PREFIX.is_match(prefix) {
            return Err(invalid(format!("\"{prefix}\" cannot start a unit name")));
        }
        if !ACCOUNT.is_match(user) {
            return Err(invalid(format!("\"{user}\" is not a user name systemd accepts")));
        }
        if let Some(group) = group.filter(|g| !ACCOUNT.is_match(g)) {
            return Err(invalid(format!("\"{group}\" is not a group name systemd accepts")));
        }
        Ok(Self {
            base: base.to_owned(),
            prefix: prefix.to_owned(),
            binary: binary.to_owned(),
            user: user.to_owned(),
            group: group.map(str::to_owned),
        })
    }

    /// `new`, with the user left out when `None`: the owner of the
    /// application's folder, who deployed it. An implicit root is refused: a
    /// worker running as root is a decision somebody has to type.
    pub fn for_deployment(
        base: &Path,
        prefix: &str,
        binary: &Path,
        user: Option<&str>,
        group: Option<&str>,
    ) -> SystemResult<Self> {
        let user = match user.filter(|u| !u.is_empty()) {
            Some(user) => user.to_owned(),
            None => {
                let owner =
                    owner_of(base).ok_or_else(|| invalid("whose folder this is cannot be told here: pass --user"))?;
                if owner == "root" {
                    return Err(invalid(
                        "the application's folder belongs to root: pass --user (--user=root if that is truly meant)",
                    ));
                }
                owner
            }
        };
        Self::new(base, prefix, binary, &user, group.filter(|g| !g.is_empty()))
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn worker_template(&self) -> String {
        format!("{}-worker@.service", self.prefix)
    }

    /// The unit that runs a worker on `queue`.
    pub fn worker(&self, queue: &str) -> SystemResult<String> {
        match QUEUE.is_match(queue) {
            true => Ok(format!("{}-worker@{queue}.service", self.prefix)),
            false => Err(invalid(format!(
                "\"{queue}\" is not a queue name for a unit: letters, digits, _ and -"
            ))),
        }
    }

    pub fn scheduler_service(&self) -> String {
        format!("{}-scheduler.service", self.prefix)
    }

    pub fn scheduler_timer(&self) -> String {
        format!("{}-scheduler.timer", self.prefix)
    }

    /// Whether `unit` is one this generates: its timer, its scheduler, or a worker instance.
    pub fn owns(&self, unit: &str) -> bool {
        if unit == self.scheduler_timer() || unit == self.scheduler_service() {
            return true;
        }
        unit.strip_prefix(&format!("{}-worker@", self.prefix))
            .and_then(|rest| rest.strip_suffix(".service"))
            .is_some_and(|queue| QUEUE.is_match(queue))
    }

    /// The worker template, the scheduler service and its timer.
    pub fn files(&self) -> SystemResult<Vec<UnitFile>> {
        Ok(vec![
            UnitFile {
                name: self.worker_template(),
                contents: self.worker_contents()?,
            },
            UnitFile {
                name: self.scheduler_service(),
                contents: self.scheduler_contents()?,
            },
            UnitFile {
                name: self.scheduler_timer(),
                contents: self.timer_contents(),
            },
        ])
    }

    fn worker_contents(&self) -> SystemResult<String> {
        let exec = self.exec(&[
            "queue:work",
            "--queue=%i",
            &format!("--max-jobs={MAX_JOBS}"),
            &format!("--max-time={MAX_TIME}"),
            &format!("--memory={MAX_MEMORY}"),
        ])?;
        let mut service = self.account();
        service.extend([
            ("WorkingDirectory", quote(&literal(&self.base))?),
            ("ExecStart", exec),
            ("Restart", "always".into()),
            ("RestartSec", "1".into()),
        ]);
        service.extend(hardening());
        Ok(render(&[
            (
                "Unit",
                vec![
                    ("Description", format!("{} queue worker (%i)", self.prefix)),
                    ("After", "network-online.target".into()),
                    ("Wants", "network-online.target".into()),
                ],
            ),
            ("Service", service),
            ("Install", vec![("WantedBy", "multi-user.target".into())]),
        ]))
    }

    fn scheduler_contents(&self) -> SystemResult<String> {
        let mut service = vec![("Type", "oneshot".to_owned())];
        service.extend(self.account());
        service.extend([
            ("WorkingDirectory", quote(&literal(&self.base))?),
            ("ExecStart", self.exec(&["schedule:run"])?),
        ]);
        service.extend(hardening());
        Ok(render(&[
            (
                "Unit",
                vec![
                    ("Description", format!("{} scheduler (schedule:run)", self.prefix)),
                    ("After", "network-online.target".into()),
                    ("Wants", "network-online.target".into()),
                ],
            ),
            ("Service", service),
        ]))
    }

    fn timer_contents(&self) -> String {
        render(&[
            (
                "Unit",
                vec![("Description", format!("{} scheduler, every minute", self.prefix))],
            ),
            (
                "Timer",
                vec![
                    ("OnCalendar", "*-*-* *:*:00".into()),
                    ("AccuracySec", "1s".into()),
                    ("Persistent", "false".into()),
                    ("Unit", self.scheduler_service()),
                ],
            ),
            ("Install", vec![("WantedBy", "timers.target".into())]),
        ])
    }

    fn account(&self) -> Vec<(&'static str, String)> {
        let mut account = vec![("User", self.user.clone())];
        if let Some(group) = &self.group {
            account.push(("Group", group.clone()));
        }
        account
    }

    fn exec(&self, arguments: &[&str]) -> SystemResult<String> {
        let mut words = vec![quote(&literal(&self.binary))?];
        for argument in arguments {
            words.push(quote(argument)?);
        }
        Ok(words.join(" "))
    }
}

/// What every unit can give up without the application noticing. Nothing that
/// restricts the filesystem: a module may write where its configuration says.
fn hardening() -> [(&'static str, String); 2] {
    [("NoNewPrivileges", "yes".into()), ("PrivateTmp", "yes".into())]
}

/// A path as systemd must read it: `%` starts a specifier, so a literal one is `%%`.
fn literal(path: &Path) -> String {
    path.to_string_lossy().replace('%', "%%")
}

/// systemd's own quoting. A line break is refused outright: it would end the
/// setting even inside quotes, and what followed would be a directive of
/// somebody's choosing in a unit that runs as a service.
fn quote(word: &str) -> SystemResult<String> {
    if word.contains(['\r', '\n', '\0']) {
        return Err(invalid("a unit file setting cannot contain a line break"));
    }
    if PLAIN.is_match(word) {
        return Ok(word.to_owned());
    }
    let escaped = word.replace('\\', "\\\\").replace('"', "\\\"").replace('$', "\\$");
    Ok(format!("\"{escaped}\""))
}

fn render(sections: &[(&str, Vec<(&str, String)>)]) -> String {
    let mut lines = vec!["# Generated by system:systemd:generate. Regenerate rather than edit.".to_owned()];
    for (section, settings) in sections {
        lines.push(String::new());
        lines.push(format!("[{section}]"));
        lines.extend(settings.iter().map(|(key, value)| format!("{key}={value}")));
    }
    lines.join("\n") + "\n"
}

#[cfg(unix)]
fn owner_of(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let uid = path.metadata().ok()?.uid();
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        (fields.len() > 2 && fields[2].parse() == Ok(uid)).then(|| fields[0].to_owned())
    })
}

#[cfg(not(unix))]
fn owner_of(_: &Path) -> Option<String> {
    None
}

/// What [`SystemdManager::install`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Installed {
    pub written: Vec<String>,
    pub unchanged: Vec<String>,
    pub enabled: Vec<String>,
}

/// What [`SystemdManager::remove`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Removed {
    pub disabled: Vec<String>,
    pub deleted: Vec<String>,
}

/// Installs and removes an application's systemd units.
///
/// **Privilege is the operating system's.** Unit files live where only root
/// writes, and enabling one needs root. This refuses up front when that is
/// plainly missing, rather than writing two files of three.
///
/// **Idempotent**: an unchanged file is not rewritten, and enabling an
/// enabled unit is nothing to systemd, so installing on every deployment is
/// safe. systemctl is the [`ServiceManager`]'s to run, as everywhere else.
pub struct SystemdManager {
    services: Arc<ServiceManager>,
    directory: PathBuf,
    runtime_directory: Option<PathBuf>,
    privileged: Option<bool>,
}

impl SystemdManager {
    pub fn new(services: Arc<ServiceManager>) -> Self {
        Self {
            services,
            directory: DIRECTORY.into(),
            runtime_directory: Some(RUNTIME_DIRECTORY.into()),
            privileged: None,
        }
    }

    /// Where unit files go, instead of /etc/systemd/system.
    pub fn directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.directory = directory.into();
        self
    }

    /// Where to look for a running systemd; `None` skips the check.
    pub fn runtime_directory(mut self, directory: Option<PathBuf>) -> Self {
        self.runtime_directory = directory;
        self
    }

    /// Whether this runs as root; `None` asks the operating system.
    pub fn privileged(mut self, privileged: Option<bool>) -> Self {
        self.privileged = privileged;
        self
    }

    pub fn unit_directory(&self) -> &Path {
        &self.directory
    }

    /// Whether this application's scheduler timer is installed.
    pub fn has_scheduler(&self, units: &SystemdUnits) -> bool {
        self.directory.join(units.scheduler_timer()).is_file()
    }

    /// Writes the units, reloads systemd, and enables and starts the timer
    /// (unless `scheduler` is false) and a worker per queue.
    pub async fn install(&self, units: &SystemdUnits, queues: &[String], scheduler: bool) -> SystemResult<Installed> {
        self.usable()?;
        // Named before anything is written, so a bad queue changes nothing.
        let mut enable = Vec::new();
        if scheduler {
            enable.push(units.scheduler_timer());
        }
        for queue in queues {
            let worker = units.worker(queue)?;
            if !enable.contains(&worker) {
                enable.push(worker);
            }
        }
        let mut installed = Installed::default();
        for file in units.files()? {
            let path = self.directory.join(&file.name);
            if std::fs::read_to_string(&path).is_ok_and(|c| c == file.contents) {
                installed.unchanged.push(file.name);
                continue;
            }
            std::fs::write(&path, &file.contents)
                .map_err(|e| failed(format!("{} could not be written: {}", path.display(), e.kind())))?;
            set_mode(&path);
            installed.written.push(file.name);
        }
        self.services.reload_unit_files().await?;
        if !enable.is_empty() {
            let timer = units.scheduler_timer();
            let timer_was_on = scheduler && self.enabled(units).contains(&timer);
            if let Err(failure) = self.services.enable_units(units, &enable).await {
                // A timer this started, beside workers that failed, would run
                // the schedule with no way to say so.
                if scheduler
                    && !timer_was_on
                    && self.enabled(units).contains(&timer)
                    && let Err(cleanup) = self.services.disable_units(units, std::slice::from_ref(&timer)).await
                {
                    return Err(failed(format!(
                        "{failure}; and {timer} could not be stopped again ({cleanup}): stop it by hand"
                    )));
                }
                return Err(failure);
            }
        }
        installed.enabled = enable;
        let details = context([
            ("written", json!(installed.written.join(" "))),
            ("enabled", json!(installed.enabled.join(" "))),
        ]);
        self.audit()
            .record(
                "system.systemd.installed",
                Outcome::Succeeded,
                Some(units.prefix()),
                details,
            )
            .await;
        Ok(installed)
    }

    /// Stops and disables whatever of this application's is enabled, then
    /// deletes its files.
    pub async fn remove(&self, units: &SystemdUnits) -> SystemResult<Removed> {
        self.usable()?;
        let mut removed = Removed {
            disabled: self.enabled(units),
            ..Removed::default()
        };
        if !removed.disabled.is_empty() {
            self.services.disable_units(units, &removed.disabled).await?;
        }
        for file in units.files()? {
            let path = self.directory.join(&file.name);
            if path.is_file() {
                std::fs::remove_file(&path)
                    .map_err(|e| failed(format!("{} could not be deleted: {}", path.display(), e.kind())))?;
                removed.deleted.push(file.name);
            }
        }
        if !removed.deleted.is_empty() {
            self.services.reload_unit_files().await?;
        }
        let details = context([
            ("disabled", json!(removed.disabled.join(" "))),
            ("deleted", json!(removed.deleted.join(" "))),
        ]);
        self.audit()
            .record(
                "system.systemd.removed",
                Outcome::Succeeded,
                Some(units.prefix()),
                details,
            )
            .await;
        Ok(removed)
    }

    /// This application's enabled units, found by the links `enable` leaves
    /// in `*.wants/`.
    pub fn enabled(&self, units: &SystemdUnits) -> Vec<String> {
        let mut found = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.directory) else {
            return found;
        };
        for wants in entries.flatten() {
            if !wants.file_name().to_string_lossy().ends_with(".wants") {
                continue;
            }
            for link in std::fs::read_dir(wants.path()).into_iter().flatten().flatten() {
                let name = link.file_name().to_string_lossy().into_owned();
                let worker = name != units.scheduler_service() && units.owns(&name);
                if (name == units.scheduler_timer() || worker) && !found.contains(&name) {
                    found.push(name);
                }
            }
        }
        found.sort();
        found
    }

    fn audit(&self) -> &crate::Audit {
        self.services.audit()
    }

    fn usable(&self) -> SystemResult<()> {
        if self.runtime_directory.as_ref().is_some_and(|d| !d.is_dir()) {
            return Err(SystemError::Unsupported(
                "systemd is not running on this machine".into(),
            ));
        }
        let writable =
            self.directory.is_dir() && std::fs::metadata(&self.directory).is_ok_and(|m| !m.permissions().readonly());
        if !self.privileged.unwrap_or_else(is_root) || !writable {
            return Err(SystemError::Refused(format!(
                "installing units needs root and a writable {}: run it as root",
                self.directory.display()
            )));
        }
        Ok(())
    }
}

#[cfg(unix)]
fn set_mode(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644));
}

#[cfg(not(unix))]
fn set_mode(_: &Path) {}

/// Whether this process's effective user is root, from /proc.
fn is_root() -> bool {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return false;
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|ids| ids.split_whitespace().nth(1))
        .is_some_and(|effective| effective == "0")
}
