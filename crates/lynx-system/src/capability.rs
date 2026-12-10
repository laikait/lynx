use std::sync::Arc;

use lynx_auth::{Authorizer, Identity};
use lynx_core::{Error, RequestContext, Result};
use serde_json::json;

use crate::audit::{Audit, Outcome, context};

/// The capabilities a module checks before it asks for a system operation.
///
/// They are ordinary capabilities: declared by the module that checks them,
/// granted by roles, listed by `auth:access`. **Two questions, both
/// required**: the capability says this person may; the configuration says
/// the application will. Holding `system.service.restart` does not let anyone
/// restart a service `system.services` does not list.
///
/// Grant them one at a time: `system.*` and `*` include
/// `system.shell.execute`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemCapability {
    CommandExecute,
    ShellExecute,
    ProcessStart,
    ProcessTerminate,
    CronRead,
    CronManage,
    ServiceRead,
    ServiceStart,
    ServiceStop,
    ServiceRestart,
    ServiceReload,
    ServiceEnable,
    ServiceDisable,
    FilesystemRead,
    FilesystemWrite,
    FilesystemDelete,
    PermissionChmod,
    PermissionChown,
    InfoRead,
}

impl SystemCapability {
    pub const ALL: [Self; 19] = [
        Self::CommandExecute,
        Self::ShellExecute,
        Self::ProcessStart,
        Self::ProcessTerminate,
        Self::CronRead,
        Self::CronManage,
        Self::ServiceRead,
        Self::ServiceStart,
        Self::ServiceStop,
        Self::ServiceRestart,
        Self::ServiceReload,
        Self::ServiceEnable,
        Self::ServiceDisable,
        Self::FilesystemRead,
        Self::FilesystemWrite,
        Self::FilesystemDelete,
        Self::PermissionChmod,
        Self::PermissionChown,
        Self::InfoRead,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::CommandExecute => "system.command.execute",
            Self::ShellExecute => "system.shell.execute",
            Self::ProcessStart => "system.process.start",
            Self::ProcessTerminate => "system.process.terminate",
            Self::CronRead => "system.cron.read",
            Self::CronManage => "system.cron.manage",
            Self::ServiceRead => "system.service.read",
            Self::ServiceStart => "system.service.start",
            Self::ServiceStop => "system.service.stop",
            Self::ServiceRestart => "system.service.restart",
            Self::ServiceReload => "system.service.reload",
            Self::ServiceEnable => "system.service.enable",
            Self::ServiceDisable => "system.service.disable",
            Self::FilesystemRead => "system.filesystem.read",
            Self::FilesystemWrite => "system.filesystem.write",
            Self::FilesystemDelete => "system.filesystem.delete",
            Self::PermissionChmod => "system.permission.chmod",
            Self::PermissionChown => "system.permission.chown",
            Self::InfoRead => "system.info.read",
        }
    }

    /// What a person granting it is told.
    pub fn description(self) -> &'static str {
        match self {
            Self::CommandExecute => "Run the programs the application runs on the server.",
            Self::ShellExecute => {
                "Run the application's shell scripts on the server, with whatever those scripts can do."
            }
            Self::ProcessStart => "Start long-running programs on the server.",
            Self::ProcessTerminate => "Stop programs the application started on the server.",
            Self::CronRead => "See the application's scheduled jobs in the server crontab.",
            Self::CronManage => "Install and remove the application's jobs in the server crontab.",
            Self::ServiceRead => "See whether server services are running.",
            Self::ServiceStart => "Start server services the policy allows.",
            Self::ServiceStop => "Stop server services the policy allows, which takes them offline.",
            Self::ServiceRestart => "Restart server services the policy allows.",
            Self::ServiceReload => "Reload the configuration of server services the policy allows.",
            Self::ServiceEnable => "Make server services the policy allows start at boot.",
            Self::ServiceDisable => "Stop server services the policy allows from starting at boot.",
            Self::FilesystemRead => "Read files in the server directories the policy allows.",
            Self::FilesystemWrite => "Create and change files in the server directories the policy allows.",
            Self::FilesystemDelete => "Delete files in the server directories the policy allows.",
            Self::PermissionChmod => "Change file permissions in the server directories the policy allows.",
            Self::PermissionChown => "Change the owner or group of files in the server directories the policy allows.",
            Self::InfoRead => "See the server's operating system, kernel, memory, disks and load.",
        }
    }
}

/// What an authorization listener is shown for a system capability: which
/// one, and on what. A listener can refuse by target ("may restart nginx, not
/// php-fpm"); it cannot grant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemOperation {
    pub capability: SystemCapability,
    pub target: Option<String>,
}

/// An error unless `identity` holds `capability` for `target`; audited either
/// way, naming who asked, which the managers that act next never know.
pub async fn authorize(
    authorizer: &Authorizer,
    audit: &Audit,
    ctx: &RequestContext,
    identity: &Identity,
    capability: SystemCapability,
    target: Option<&str>,
) -> Result<()> {
    let operation = Arc::new(SystemOperation {
        capability,
        target: target.map(str::to_owned),
    });
    let allowed = authorizer
        .allows_on(ctx, identity, capability.name(), operation)
        .await?;
    let (event, outcome) = match allowed {
        true => ("system.authorization.granted", Outcome::Succeeded),
        false => ("system.authorization.denied", Outcome::Refused),
    };
    let principal = (!identity.is_guest()).then(|| identity.id.clone());
    let details = context([
        ("capability", json!(capability.name())),
        ("principal", json!(principal)),
        ("guest", json!(identity.is_guest())),
    ]);
    audit.record(event, outcome, target, details).await;
    match (allowed, identity.is_guest()) {
        (true, _) => Ok(()),
        (false, true) => Err(Error::http(401, "You need to be logged in.")),
        (false, false) => Err(Error::http(
            403,
            format!("This account does not have \"{}\".", capability.name()),
        )),
    }
}
