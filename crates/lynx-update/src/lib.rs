//! Updating an application's copy of the framework to a newer release.
//!
//! A LYNX application is a copy of the framework, not a dependency fetched
//! from a registry: `crates/` sits in the same tree as the application's
//! `app/`, `modules/` and `config/`. So `cargo update` never brings new
//! framework code. This does: it fetches a release, works out file by file
//! what may be replaced ([`Updater`]), stops if a framework file was edited
//! here, backs up everything it changes, and merges the workspace
//! `Cargo.toml` key by key ([`merge_cargo`]).
//!
//! Releases come from GitHub ([`GithubSource`]) or from an archive already on
//! this machine ([`ArchiveSource`]). Each carries a [`Manifest`]: every file,
//! its SHA-256, and whose it is.
//!
//! What differs from LPHP:
//!
//! - releases are `.tar.gz`, not `.zip`;
//! - the merged file is the workspace `Cargo.toml`, merged with its comments
//!   and layout kept, and `Cargo.lock` is never written: Cargo brings it up
//!   to date on the next build;
//! - no recovery script is written into the backup: the program running the
//!   update is already built, so `framework:rollback` still works after an
//!   update that failed halfway, or whose code does not compile.
//!
//! Updating the source is half of it. The other half, putting a built program
//! in place on a server, is [`Deployer`]: see the `deploy` module.

mod archive;
mod deploy;
mod error;
mod github;
mod manifest;
mod merge;
mod plan;
mod updater;
mod version;

use std::path::{Path, PathBuf};

pub use archive::{ArchiveSource, MAX_ENTRIES, MAX_UNPACKED, Packed, extract, pack, unpack, verify};
pub use deploy::{
    Backup, Bundle, DEPLOY, DeployOptions, Deployed, Deployer, FOLDERS, Host, Installed, RolledBackDeploy, make_bundle,
};
pub use error::{UpdateError, UpdateResult};
pub use github::{GithubSource, MAX_DOWNLOAD, archive_name};
pub use manifest::{Entry, Manifest, Role, hash_file};
pub use merge::{CargoMerge, merge_cargo};
pub use plan::{Conflict, UpdatePlan};
pub use updater::{RolledBack, Updater};
pub use version::Version;

/// The framework version this program was built from.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Where releases are downloaded and unpacked, under the application.
pub const WORK: &str = "system/update";

/// A new folder under [`WORK`] for one download.
pub fn work_folder(base: &Path) -> PathBuf {
    let mut random = [0u8; 8];
    // Without randomness the time still tells two downloads apart.
    if getrandom::fill(&mut random).is_err() {
        random = jiff::Timestamp::now().as_nanosecond().to_le_bytes()[..8]
            .try_into()
            .unwrap_or_default();
    }
    base.join(WORK).join(manifest::hex(&random))
}

/// An unpacked framework release: its folder and the manifest it shipped with.
#[derive(Debug, Clone)]
pub struct Release {
    pub root: PathBuf,
    pub manifest: Manifest,
}

/// Where releases come from.
pub enum Source {
    Github(GithubSource),
    Archive(ArchiveSource),
}

impl Source {
    /// The newest release's version.
    pub async fn latest(&self) -> UpdateResult<Version> {
        match self {
            Self::Github(github) => github.latest().await,
            Self::Archive(archive) => archive.latest(),
        }
    }

    /// Download, verify and unpack `version` under `work`.
    pub async fn fetch(&self, version: Version, work: &Path) -> UpdateResult<Release> {
        match self {
            Self::Github(github) => github.fetch(version, work).await,
            Self::Archive(archive) => archive.fetch(version, work),
        }
    }

    /// The manifest `version` shipped with, without fetching the whole release.
    pub async fn manifest(&self, version: Version) -> Option<Manifest> {
        match self {
            Self::Github(github) => github.manifest(version).await,
            Self::Archive(archive) => archive.manifest(version),
        }
    }

    /// For messages: `github.com/laikait/lynx`, `lynx-v1.2.0.tar.gz`.
    pub fn describe(&self) -> String {
        match self {
            Self::Github(github) => github.describe(),
            Self::Archive(archive) => archive.describe(),
        }
    }
}

/// Whether an update from `installed` to `target` may go ahead: going back
/// needs `force`, and crossing a major version needs `major`.
pub fn check_target(installed: Version, target: Version, force: bool, major: bool) -> UpdateResult<()> {
    if target < installed && !force {
        return Err(UpdateError::downgrade(&installed.to_string(), &target.to_string()));
    }
    if target.major > installed.major && !major {
        return Err(UpdateError::major_upgrade(&installed.to_string(), &target.to_string()));
    }
    Ok(())
}

/// The sections of UPGRADING.md that apply to one update.
///
/// UPGRADING.md has a `## To X.Y.Z` section per release. An update from A to
/// B needs every section for a version after A, up to and including B, newest
/// first as the file has them.
pub fn upgrade_notes(markdown: &str, from: Version, to: Version) -> Vec<String> {
    let mut sections = Vec::new();
    let mut current: Option<String> = None;
    let mut finish = |section: Option<String>| {
        if let Some(section) = section {
            sections.push(section.trim_end().to_owned() + "\n");
        }
    };
    for line in markdown.lines() {
        if line.starts_with("## ") {
            finish(current.take());
            let version = line
                .strip_prefix("## To ")
                .and_then(|rest| rest.split([' ', ',', ':']).next())
                .and_then(Version::parse);
            if version.is_some_and(|v| v > from && v <= to) {
                current = Some(String::new());
            }
        }
        if let Some(section) = current.as_mut() {
            section.push_str(line);
            section.push('\n');
        }
    }
    finish(current);
    sections
}
