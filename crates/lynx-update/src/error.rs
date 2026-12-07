use std::fmt;

/// A framework update could not be planned, fetched, applied or rolled back.
///
/// Every message names only paths, versions and repositories: never the
/// contents of a file or of a response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateError(String);

pub type UpdateResult<T> = std::result::Result<T, UpdateError>;

impl UpdateError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    pub fn message(&self) -> &str {
        &self.0
    }

    pub(crate) fn unreadable_manifest(path: &str, why: &str) -> Self {
        Self(format!("{path} is not a framework manifest: {why}."))
    }

    pub(crate) fn unsafe_path(path: &str) -> Self {
        Self(format!(
            "The release names \"{path}\", which is outside the application or in a place an update never \
             writes. Nothing was changed."
        ))
    }

    pub fn no_baseline(version: &str) -> Self {
        Self(format!(
            "framework.json is missing and the manifest of {version} could not be found, so local edits cannot \
             be told from the release. Download framework.json from the {version} release and pass \
             --baseline=<that file>."
        ))
    }

    pub(crate) fn download(url: &str, why: &str) -> Self {
        Self(format!("Could not download {url}: {why}."))
    }

    pub(crate) fn checksum(file: &str) -> Self {
        Self(format!(
            "{file} does not match its published SHA-256 checksum. It was not unpacked; download it again."
        ))
    }

    pub(crate) fn not_a_release(path: &str) -> Self {
        Self(format!("{path} is not a LYNX release: it has no framework.json."))
    }

    pub(crate) fn version_mismatch(expected: &str, found: &str) -> Self {
        Self(format!(
            "Expected release {expected}, but its framework.json says {found}."
        ))
    }

    pub(crate) fn downgrade(installed: &str, target: &str) -> Self {
        Self(format!(
            "{target} is older than the installed {installed}. Pass --force to go back anyway; \
             framework:rollback undoes the last update instead."
        ))
    }

    pub(crate) fn major_upgrade(installed: &str, target: &str) -> Self {
        Self(format!(
            "{installed} to {target} is a major upgrade, which may remove what this application uses. Read \
             UPGRADING.md in the release, then pass --major."
        ))
    }

    pub(crate) fn unwritable(path: &str, why: impl fmt::Display) -> Self {
        Self(format!("{path} could not be written: {why}."))
    }

    pub(crate) fn no_backup() -> Self {
        Self("There is no framework update to roll back: system/Backups/ holds none.".to_owned())
    }

    pub(crate) fn invalid_release_file(path: &str) -> Self {
        Self(format!(
            "Release file \"{path}\" is missing or differs from its manifest."
        ))
    }

    pub(crate) fn not_latest_backup(path: &str) -> Self {
        Self(format!(
            "\"{path}\" is not the latest backup. Roll back newer updates first."
        ))
    }
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UpdateError {}

impl From<UpdateError> for lynx_core::Error {
    fn from(error: UpdateError) -> Self {
        lynx_core::Error::internal(error.0)
    }
}
