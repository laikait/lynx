//! Who owns a path on the server, and what they may do with it.

use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::json;

use crate::audit::{Audit, context};
use crate::error::{SystemError, SystemResult, invalid, refused};
use crate::filesystem::{FilesystemPolicy, blocking, outcome};

static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z_][a-z0-9_-]{0,31}$").expect("a valid pattern"));

/// Changes the mode, owner and group of paths, inside the directories a
/// [`FilesystemPolicy`] allows writing; `system.permissions.owners` and
/// `.groups`.
///
/// ```ignore
/// permissions.chmod("/srv/app/storage/uploads", 0o775).await?;
/// permissions.chgrp("/srv/app/storage/uploads", "www-data").await?;
/// ```
///
/// **Every change is privileged, so every one is bounded twice.** The path
/// must be one the policy allows writing, resolved the same way: links
/// followed and checked, `..` refused. And:
///
/// - **A mode is 0 to 0777.** setuid, setgid and sticky bits are refused: a
///   setuid file runs code as its owner, and an application has no need to
///   make one.
/// - **Nothing is made world-writable.** Grant a group instead.
/// - **Ownership goes only to the users and groups listed.** There is no
///   default and no wildcard, so giving a file to root is refused unless root
///   was listed on purpose.
///
/// These are checked in that order, then the path, then the platform, and
/// only then is anything changed.
///
/// **Privilege is the operating system's.** Changing an owner needs root;
/// changing a mode needs to own the file. Nothing here escalates. Windows has
/// neither in the POSIX sense, and every change is refused there rather than
/// half-applied.
///
/// Users and groups are looked up by name in `/etc/passwd` and `/etc/group`.
/// Every change and refusal is audited: `system.permission.changed`,
/// `.refused`, `.failed`.
#[derive(Clone)]
pub struct PermissionManager {
    policy: FilesystemPolicy,
    owners: Vec<String>,
    groups: Vec<String>,
    audit: Audit,
    enabled: bool,
    accounts: PathBuf,
}

impl PermissionManager {
    /// `owners` and `groups` are who files may be given to.
    pub fn new<O, G>(policy: FilesystemPolicy, owners: O, groups: G) -> SystemResult<Self>
    where
        O: IntoIterator,
        O::Item: Into<String>,
        G: IntoIterator,
        G::Item: Into<String>,
    {
        let owners: Vec<String> = owners.into_iter().map(Into::into).collect();
        let groups: Vec<String> = groups.into_iter().map(Into::into).collect();
        for owner in &owners {
            check_name("user", owner)?;
        }
        for group in &groups {
            check_name("group", group)?;
        }
        Ok(Self {
            policy,
            owners,
            groups,
            audit: Audit::none(),
            enabled: true,
            accounts: PathBuf::from("/etc"),
        })
    }

    pub fn audit(mut self, audit: Audit) -> Self {
        self.audit = audit;
        self
    }

    /// `system.enabled`: false refuses every change.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Reads `passwd` and `group` from this folder instead of `/etc`: for tests.
    pub fn accounts_in(mut self, folder: impl Into<PathBuf>) -> Self {
        self.accounts = folder.into();
        self
    }

    pub fn owners(&self) -> &[String] {
        &self.owners
    }

    pub fn groups(&self) -> &[String] {
        &self.groups
    }

    pub async fn chmod(&self, path: &str, mode: u32) -> SystemResult<()> {
        let details = context([("operation", json!("chmod")), ("mode", json!(format!("{mode:04o}")))]);
        let check = move || {
            if mode > 0o777 {
                return Err(invalid(format!(
                    "mode {mode:04o} is not usable. A mode is 0 to 0777; setuid, setgid and sticky bits are refused."
                )));
            }
            if mode & 0o002 != 0 {
                return Err(refused(format!(
                    "mode {mode:04o} lets every user on the machine write. That is refused: grant a group instead."
                )));
            }
            Ok(())
        };
        self.change(path, details, check, Change::Mode(mode)).await
    }

    pub async fn chown(&self, path: &str, user: &str) -> SystemResult<()> {
        let details = context([("operation", json!("chown")), ("user", json!(user))]);
        let check = self.allowed("user", user, &self.owners);
        self.change(path, details, move || check, Change::Owner(user.to_owned()))
            .await
    }

    pub async fn chgrp(&self, path: &str, group: &str) -> SystemResult<()> {
        let details = context([("operation", json!("chgrp")), ("group", json!(group))]);
        let check = self.allowed("group", group, &self.groups);
        self.change(path, details, move || check, Change::Group(group.to_owned()))
            .await
    }

    fn allowed(&self, kind: &str, name: &str, listed: &[String]) -> SystemResult<()> {
        check_name(kind, name)?;
        match listed.iter().any(|l| l == name) {
            true => Ok(()),
            false => Err(refused(format!(
                "nothing allows giving files to {kind} \"{name}\". Ownership changes are refused \
                 unless the {kind} is listed in system.permissions."
            ))),
        }
    }

    async fn change(
        &self,
        path: &str,
        details: serde_json::Map<String, serde_json::Value>,
        check: impl FnOnce() -> SystemResult<()> + Send + 'static,
        change: Change,
    ) -> SystemResult<()> {
        let (policy, accounts, shown) = (self.policy.clone(), self.accounts.clone(), path.to_owned());
        let result = match self.enabled {
            false => Err(SystemError::Disabled),
            true => {
                blocking(move || {
                    check()?;
                    let resolved = policy.resolve(&shown, true, true)?;
                    apply(&resolved, &change, &accounts, &shown)
                })
                .await
            }
        };
        let (event, outcome) = outcome("system.permission", &result);
        self.audit.record(&event, outcome, Some(path), details).await;
        result
    }
}

// Read only where there are permissions to change.
#[cfg_attr(not(unix), allow(dead_code))]
enum Change {
    Mode(u32),
    Owner(String),
    Group(String),
}

#[cfg(unix)]
fn apply(path: &std::path::Path, change: &Change, accounts: &std::path::Path, shown: &str) -> SystemResult<()> {
    use std::os::unix::fs::PermissionsExt;

    let done = match change {
        Change::Mode(mode) => std::fs::set_permissions(path, std::fs::Permissions::from_mode(*mode)),
        Change::Owner(user) => {
            let uid = id(&accounts.join("passwd"), user).ok_or_else(|| unknown("user", user, "passwd"))?;
            std::os::unix::fs::chown(path, Some(uid), None)
        }
        Change::Group(group) => {
            let gid = id(&accounts.join("group"), group).ok_or_else(|| unknown("group", group, "group"))?;
            std::os::unix::fs::chown(path, None, Some(gid))
        }
    };
    done.map_err(|_| {
        let operation = match change {
            Change::Mode(_) => "change the mode of",
            Change::Owner(_) => "change the owner of",
            Change::Group(_) => "change the group of",
        };
        crate::error::failed(format!(
            "could not {operation} \"{shown}\". Changing ownership needs root; changing a mode needs \
             to own the file. Nothing was changed."
        ))
    })
}

#[cfg(not(unix))]
fn apply(_: &std::path::Path, _: &Change, _: &std::path::Path, _: &str) -> SystemResult<()> {
    Err(SystemError::Unsupported(
        "permissions and ownership are POSIX; on Windows they are refused rather than half-applied".into(),
    ))
}

/// The numeric id of a name in a `passwd` or `group` file: its third field.
#[cfg(unix)]
fn id(file: &std::path::Path, name: &str) -> Option<u32> {
    let text = std::fs::read_to_string(file).ok()?;
    text.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next()? == name).then_some(())?;
        fields.nth(1)?.parse().ok()
    })
}

#[cfg(unix)]
fn unknown(kind: &str, name: &str, file: &str) -> SystemError {
    SystemError::NotFound(format!("there is no {kind} named \"{name}\" in /etc/{file}"))
}

fn check_name(kind: &str, name: &str) -> SystemResult<()> {
    match NAME.is_match(name) {
        true => Ok(()),
        false => Err(invalid(format!(
            "the {kind} name is invalid. A name is lowercase letters, digits, underscore and dash, \
             starting with a letter or underscore, at most 32 characters."
        ))),
    }
}
