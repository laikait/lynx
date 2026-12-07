use std::fmt;

/// Why a system operation did not happen, or did not finish.
///
/// A command that ran and failed is not one of these: it is a
/// [`CommandResult`](crate::CommandResult), because its output is the
/// explanation. These are for everything that stops it earlier, or an
/// operation whose own step failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemError {
    /// What was asked for cannot be: a relative path, a shell as a program,
    /// a name systemd or cron would misread. A mistake in the code asking.
    Invalid(String),
    /// A policy said no: the command allowlist, `system.services`, shell
    /// scripts being off, too many commands running, a unit that is not this
    /// application's.
    Refused(String),
    /// The program, script, folder or service is not there.
    NotFound(String),
    /// Not on this operating system, or not without systemd running.
    Unsupported(String),
    /// It was tried and did not work: a process that could not start, a
    /// crontab or unit file that could not be written, systemctl failing.
    Failed(String),
    /// `system.enabled` is false.
    Disabled,
}

impl fmt::Display for SystemError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(m) | Self::Refused(m) | Self::NotFound(m) | Self::Unsupported(m) | Self::Failed(m) => {
                f.write_str(m)
            }
            Self::Disabled => f.write_str("system operations are switched off (system.enabled is false)"),
        }
    }
}

impl std::error::Error for SystemError {}

impl From<SystemError> for lynx_core::Error {
    fn from(error: SystemError) -> Self {
        lynx_core::Error::internal(error)
    }
}

pub type SystemResult<T> = Result<T, SystemError>;

pub(crate) fn invalid(message: impl Into<String>) -> SystemError {
    SystemError::Invalid(message.into())
}

pub(crate) fn refused(message: impl Into<String>) -> SystemError {
    SystemError::Refused(message.into())
}

pub(crate) fn failed(message: impl Into<String>) -> SystemError {
    SystemError::Failed(message.into())
}
