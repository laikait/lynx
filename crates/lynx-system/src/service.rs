use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde_json::json;

use crate::audit::{Outcome, context};
use crate::command::Command;
use crate::error::{SystemError, SystemResult, failed, invalid, refused};
use crate::executor::Executor;
use crate::systemd::SystemdUnits;

static SERVICE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9:_.@-]{0,246}$").expect("a valid pattern"));
static OTHER_UNIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\.(target|socket|timer|mount|automount|path|slice|scope|swap|device)$").expect("a valid pattern")
});

/// systemctl's exit status for a unit it does not know.
const EXIT_NOT_FOUND: i32 = 5;

/// A change to a service.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ServiceAction {
    Start,
    Stop,
    Restart,
    Reload,
    Enable,
    Disable,
}

impl ServiceAction {
    pub const ALL: [Self; 6] = [
        Self::Start,
        Self::Stop,
        Self::Restart,
        Self::Reload,
        Self::Enable,
        Self::Disable,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
            Self::Reload => "reload",
            Self::Enable => "enable",
            Self::Disable => "disable",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.name() == name)
    }
}

/// The systemd unit a service name means: "nginx" and "nginx.service" are the
/// same unit. Anything that is not a service unit is refused, so that no name
/// reaches systemctl as an option ("-H host") or as a target
/// ("poweroff.target").
pub fn service_unit(service: &str) -> SystemResult<String> {
    let name = service.strip_suffix(".service").unwrap_or(service);
    if !SERVICE.is_match(name) || OTHER_UNIT.is_match(name) {
        return Err(invalid("that is not a service name"));
    }
    Ok(format!("{name}.service"))
}

/// Which changes to which services are allowed at all; `system.services`.
///
/// **Denied unless allowed, one action on one service at a time.** Restarting
/// nginx says nothing about stopping it, and nothing at all about ssh. There
/// is no wildcard.
///
/// This is what the application is willing to do. Who may ask for it is the
/// separate question a capability answers.
#[derive(Clone, Default, Debug)]
pub struct ServicePolicy {
    allowed: BTreeMap<String, Vec<ServiceAction>>,
}

impl ServicePolicy {
    pub fn none() -> Self {
        Self::default()
    }

    pub fn allow(mut self, service: &str, actions: &[ServiceAction]) -> SystemResult<Self> {
        let allowed = self.allowed.entry(service_unit(service)?).or_default();
        for action in actions {
            if !allowed.contains(action) {
                allowed.push(*action);
            }
        }
        Ok(self)
    }

    pub fn permits(&self, service: &str, action: ServiceAction) -> bool {
        service_unit(service).is_ok_and(|unit| self.allowed.get(&unit).is_some_and(|a| a.contains(&action)))
    }

    /// Unit to actions, for listing.
    pub fn allowed(&self) -> &BTreeMap<String, Vec<ServiceAction>> {
        &self.allowed
    }
}

/// What systemd says about one service, in its own words: "active",
/// "activating", "failed", "masked", ...
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceStatus {
    pub unit: String,
    /// loaded, not-found, masked, error, ...
    pub load_state: String,
    /// active, inactive, activating, deactivating, failed, reloading
    pub active_state: String,
    /// running, exited, dead, failed, ...
    pub sub_state: String,
    /// enabled, disabled, static, masked, ... (empty when there is no unit file)
    pub unit_file_state: String,
}

impl ServiceStatus {
    /// `systemctl show --property=...` output: one `Key=value` per line.
    pub fn from_show(unit: &str, output: &str) -> Self {
        let mut values = BTreeMap::new();
        for line in output.lines() {
            if let Some((key, value)) = line.split_once('=') {
                values.insert(key, value);
            }
        }
        let get = |key: &str| values.get(key).copied().unwrap_or_default().to_owned();
        Self {
            unit: unit.to_owned(),
            load_state: get("LoadState"),
            active_state: get("ActiveState"),
            sub_state: get("SubState"),
            unit_file_state: get("UnitFileState"),
        }
    }

    /// Whether systemd knows a unit by this name.
    pub fn exists(&self) -> bool {
        !self.load_state.is_empty() && self.load_state != "not-found"
    }

    pub fn is_active(&self) -> bool {
        self.active_state == "active"
    }

    pub fn is_failed(&self) -> bool {
        self.active_state == "failed"
    }

    /// Starts at boot.
    pub fn is_enabled(&self) -> bool {
        self.unit_file_state == "enabled"
    }
}

/// systemd services: their status, and the changes a policy allows.
///
/// **Checked in order, before anything runs:** the name is a service unit,
/// the policy allows this action on it, the machine has systemd. Only then is
/// `systemctl --no-pager --no-ask-password <verb> -- <name>.service` run,
/// through the executor (so the command allowlist and audit apply), with the
/// unit after `--` and no password prompt to wait on.
///
/// **Status needs no permission**: it changes nothing.
///
/// **Privilege is the operating system's**: root, or a polkit rule for the
/// user this runs as. This neither escalates nor works around it.
pub struct ServiceManager {
    executor: Arc<Executor>,
    policy: ServicePolicy,
    systemctl: String,
    timeout: Duration,
}

impl ServiceManager {
    pub fn new(executor: Arc<Executor>, policy: ServicePolicy) -> Self {
        Self {
            executor,
            policy,
            systemctl: "systemctl".into(),
            // systemctl waits for the job: a slow stop is still a stop.
            timeout: Duration::from_secs(120),
        }
    }

    /// Another systemctl: a name on PATH or an absolute path.
    pub fn systemctl(mut self, program: &str) -> Self {
        program.clone_into(&mut self.systemctl);
        self
    }

    pub fn policy(&self) -> &ServicePolicy {
        &self.policy
    }

    pub(crate) fn audit(&self) -> &crate::Audit {
        self.executor.audit()
    }

    pub async fn status(&self, service: &str) -> SystemResult<ServiceStatus> {
        let unit = service_unit(service)?;
        let properties = "--property=LoadState,ActiveState,SubState,UnitFileState";
        let result = self
            .executor
            .run(&self.command(&["show", properties, "--", &unit])?)
            .await?;
        if !result.successful() {
            return Err(failed(format!(
                "systemctl show failed (exit {})",
                result.exit_code.map_or("none".into(), |c| c.to_string())
            )));
        }
        Ok(ServiceStatus::from_show(&unit, &result.stdout_text()))
    }

    pub async fn start(&self, service: &str) -> SystemResult<()> {
        self.perform(ServiceAction::Start, service).await
    }

    pub async fn stop(&self, service: &str) -> SystemResult<()> {
        self.perform(ServiceAction::Stop, service).await
    }

    pub async fn restart(&self, service: &str) -> SystemResult<()> {
        self.perform(ServiceAction::Restart, service).await
    }

    pub async fn reload(&self, service: &str) -> SystemResult<()> {
        self.perform(ServiceAction::Reload, service).await
    }

    pub async fn enable(&self, service: &str) -> SystemResult<()> {
        self.perform(ServiceAction::Enable, service).await
    }

    pub async fn disable(&self, service: &str) -> SystemResult<()> {
        self.perform(ServiceAction::Disable, service).await
    }

    pub async fn perform(&self, action: ServiceAction, service: &str) -> SystemResult<()> {
        let unit = service_unit(service)?;
        let audit = self.executor.audit();
        if !self.policy.permits(&unit, action) {
            audit
                .record(
                    "system.service.refused",
                    Outcome::Refused,
                    Some(&unit),
                    context([("action", json!(action.name()))]),
                )
                .await;
            return Err(refused(format!(
                "system.services does not allow \"{}\" on {unit}",
                action.name()
            )));
        }
        let result = self.executor.run(&self.command(&[action.name(), "--", &unit])?).await?;
        let outcome = if result.successful() {
            Outcome::Succeeded
        } else {
            Outcome::Failed
        };
        let details = context([
            ("action", json!(action.name())),
            ("exit_code", json!(result.exit_code)),
            ("duration_ms", json!(result.duration.as_millis() as u64)),
        ]);
        audit
            .record("system.service.changed", outcome, Some(&unit), details)
            .await;
        match (result.successful(), result.exit_code) {
            (true, _) => Ok(()),
            (false, Some(EXIT_NOT_FOUND)) => Err(SystemError::NotFound(format!("systemd has no unit {unit}"))),
            (false, _) if result.timed_out => Err(failed(format!("{} {unit} timed out", action.name()))),
            (false, code) => Err(failed(format!(
                "{} {unit} failed (exit {}): see journalctl -u {unit}, and whether this user may change it",
                action.name(),
                code.map_or("none".into(), |c| c.to_string())
            ))),
        }
    }

    /// `systemctl daemon-reload`: systemd rereads its unit files. Starts and
    /// stops nothing, so, like a status, it needs no policy.
    pub async fn reload_unit_files(&self) -> SystemResult<()> {
        self.unit_files("daemon-reload", &[]).await
    }

    /// `systemctl enable --now`, for units this application generates (its
    /// scheduler timer, its worker instances) and nothing else. Not governed
    /// by `system.services`, which lists other software an application may
    /// touch.
    pub async fn enable_units(&self, owner: &SystemdUnits, units: &[String]) -> SystemResult<()> {
        self.owned(owner, units).await?;
        self.unit_files("enable", units).await
    }

    /// `systemctl disable --now`, under the same rule.
    pub async fn disable_units(&self, owner: &SystemdUnits, units: &[String]) -> SystemResult<()> {
        self.owned(owner, units).await?;
        self.unit_files("disable", units).await
    }

    async fn owned(&self, owner: &SystemdUnits, units: &[String]) -> SystemResult<()> {
        if let Some(unit) = units.iter().find(|u| !owner.owns(u)) {
            self.executor
                .audit()
                .record(
                    "system.service.refused",
                    Outcome::Refused,
                    Some(unit),
                    context([("action", json!("enable/disable"))]),
                )
                .await;
            return Err(refused(format!(
                "{unit} is not one of this application's units ({}-*)",
                owner.prefix()
            )));
        }
        Ok(())
    }

    async fn unit_files(&self, verb: &str, units: &[String]) -> SystemResult<()> {
        let mut arguments = vec![verb];
        if verb != "daemon-reload" {
            arguments.extend(["--now", "--"]);
            arguments.extend(units.iter().map(String::as_str));
        }
        let result = self.executor.run(&self.command(&arguments)?).await?;
        let outcome = if result.successful() {
            Outcome::Succeeded
        } else {
            Outcome::Failed
        };
        let target = (!units.is_empty()).then(|| units.join(" "));
        let details = context([
            ("action", json!(verb)),
            ("exit_code", json!(result.exit_code)),
            ("duration_ms", json!(result.duration.as_millis() as u64)),
        ]);
        self.executor
            .audit()
            .record("system.service.changed", outcome, target.as_deref(), details)
            .await;
        match result.successful() {
            true => Ok(()),
            false => Err(failed(format!(
                "systemctl {verb} failed (exit {})",
                result.exit_code.map_or("none".into(), |c| c.to_string())
            ))),
        }
    }

    fn command(&self, arguments: &[&str]) -> SystemResult<Command> {
        if cfg!(windows) {
            return Err(SystemError::Unsupported(
                "services are systemd's, which is not on Windows".into(),
            ));
        }
        Ok(Command::new(self.systemctl.clone())
            .args(["--no-pager", "--no-ask-password"])
            .args(arguments.iter().copied())
            .timeout(self.timeout))
    }
}
