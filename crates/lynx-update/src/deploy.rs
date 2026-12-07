//! Deploying a build: what `cargo build --release` made, carried to a server
//! and put in place there.
//!
//! [`make_bundle`] runs on the build machine. It packs the program with the
//! application's `templates/` and `public/` (module templates, assets and
//! migrations are inside the program already), with a `bundle.json` listing
//! every file and its SHA-256, and writes a `.sha256` beside the archive.
//! Settings in `config/` and everything in `system/` belong to the server and
//! never travel.
//!
//! [`Deployer::install`] runs on the server, from the program being replaced.
//! In order, and stopping at the first thing that fails:
//!
//! 1. the archive is checked against its `.sha256`, unpacked under
//!    `system/deploy/`, and every file against `bundle.json`;
//! 2. the new program is run once (`deploy:probe`), with this server's
//!    settings: a build for another system, or one that does not accept the
//!    settings here, stops it before anything changes;
//! 3. the named services are stopped;
//! 4. the program and the folders the bundle carries are moved into a backup
//!    under `system/Backups/app-<time>/`, and the new ones into place;
//! 5. the new program runs `migrate`;
//! 6. the services are started, and an address is asked for a 2xx.
//!
//! When 5 or 6 fails, the previous files are put back and the services
//! started again. Migrations that ran stay: the database is not rolled back.
//! [`Deployer::rollback`] puts the last backup back the same way.
//!
//! What runs the programs and the services is a [`Host`], so that this module
//! decides what happens and in which order, and the caller how.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::archive::{Packed, extract, pack, sibling, verify_file};
use crate::error::{UpdateError, UpdateResult};
use crate::manifest::{Manifest, hash_file};
use crate::updater::{Updater, backup_stamp, put, stamp};

/// The list of what a bundle holds, at its top.
pub const BUNDLE_FILE: &str = "bundle.json";

/// The folders a bundle may carry, besides the program.
pub const FOLDERS: &[&str] = &["templates", "public"];

/// Where bundles are unpacked, and the record of what is installed.
pub const DEPLOY: &str = "system/deploy";

const CURRENT: &str = "current.json";
const BACKUP_PREFIX: &str = "app-";
const BACKUP_FILE: &str = "deploy.json";
const ROLLED_BACK: &str = ".rolled-back";
/// The previous program, in a backup.
const SAVED_PROGRAM: &str = "program";
/// What a rollback took out of place, in the backup it restored.
const UNDONE: &str = "undone";

/// `bundle.json`: what a bundle carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bundle {
    pub format: u32,
    /// When it was packed, in UTC.
    pub created: String,
    /// The framework version of the program that packed it.
    pub framework: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The program's name in the bundle: `app`, or `app.exe`.
    pub binary: String,
    /// Which of [`FOLDERS`] it carries. A folder it does not carry is left
    /// alone on the server; one it carries replaces the server's whole.
    pub folders: Vec<String>,
    /// Every file but `bundle.json`, and its SHA-256.
    pub files: BTreeMap<String, String>,
}

impl Bundle {
    pub const FORMAT: u32 = 1;

    pub fn from_json(json: &str) -> UpdateResult<Self> {
        let bundle: Self = serde_json::from_str(json)
            .map_err(|e| UpdateError::new(format!("{BUNDLE_FILE} is not a bundle's list: {e}")))?;
        bundle.check()?;
        Ok(bundle)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default() + "\n"
    }

    fn check(&self) -> UpdateResult<()> {
        let bad = |why: String| Err(UpdateError::new(format!("{BUNDLE_FILE} {why}")));
        if self.format != Self::FORMAT {
            return bad(format!("is format {}, which this build does not read", self.format));
        }
        if self.binary.contains('/') || self.binary == BUNDLE_FILE || Manifest::assert_safe(&self.binary).is_err() {
            return bad(format!("names \"{}\" as the program", self.binary));
        }
        if !self.files.contains_key(&self.binary) {
            return bad("lists no program".to_owned());
        }
        let mut seen = BTreeSet::new();
        for folder in &self.folders {
            if !FOLDERS.contains(&folder.as_str()) || !seen.insert(folder) {
                return bad(format!("carries \"{folder}\", which a bundle cannot"));
            }
        }
        for (path, hash) in &self.files {
            Manifest::assert_safe(path)?;
            let carried = *path == self.binary || self.folders.iter().any(|f| path.starts_with(&format!("{f}/")));
            if !carried {
                return bad(format!("lists \"{path}\", outside what it carries"));
            }
            if hash.len() != 64 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return bad(format!("has no SHA-256 for {path}"));
            }
        }
        Ok(())
    }
}

/// Pack `program` with the application's `templates/` and `public/` into
/// `out`, and write `<out>.sha256` beside it.
pub fn make_bundle(base: &Path, program: &Path, label: Option<&str>, out: &Path) -> UpdateResult<Bundle> {
    let binary = program
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|_| program.is_file())
        .ok_or_else(|| UpdateError::new(format!("{} is not a program to bundle", program.display())))?
        .to_owned();
    let mut sources = vec![(binary.clone(), program.to_path_buf())];
    let mut folders = Vec::new();
    for folder in FOLDERS {
        let root = base.join(folder);
        if root.is_dir() {
            folders.push((*folder).to_owned());
            walk(&root, folder, &mut sources)?;
        }
    }
    let mut files = BTreeMap::new();
    for (path, source) in &sources {
        Manifest::assert_safe(path)?;
        let hash = hash_file(source).map_err(|e| UpdateError::new(format!("{path} cannot be read: {e}")))?;
        files.insert(path.clone(), hash);
    }
    let bundle = Bundle {
        format: Bundle::FORMAT,
        created: jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
        framework: crate::VERSION.to_owned(),
        label: label.filter(|l| !l.is_empty()).map(str::to_owned),
        binary,
        folders,
        files,
    };
    bundle.check()?;
    let mut entries = vec![(BUNDLE_FILE.to_owned(), Packed::Bytes(bundle.to_json().into_bytes()))];
    for (path, source) in sources {
        let program = path == bundle.binary;
        entries.push((path, Packed::File(source, program)));
    }
    pack(&entries, out)?;
    let hash = hash_file(out).map_err(|e| UpdateError::new(format!("{} cannot be read: {e}", out.display())))?;
    let name = out
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    put(&sibling(out, ".sha256"), &format!("{hash}  {name}\n"))?;
    Ok(bundle)
}

/// Every file under `root`, named `<prefix>/<path>`. A link is refused: what
/// it points at on this machine is not what it would point at on the server.
fn walk(root: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) -> UpdateResult<()> {
    let unreadable = |e: std::io::Error| UpdateError::new(format!("{} cannot be read: {e}", root.display()));
    let mut entries: Vec<_> = fs::read_dir(root)
        .map_err(unreadable)?
        .collect::<Result<_, _>>()
        .map_err(unreadable)?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let name = entry
            .file_name()
            .into_string()
            .map_err(|n| UpdateError::new(format!("{prefix}/{} is not a UTF-8 name", n.to_string_lossy())))?;
        let path = format!("{prefix}/{name}");
        let kind = entry.file_type().map_err(unreadable)?;
        if kind.is_symlink() {
            return Err(UpdateError::new(format!(
                "{path} is a link: a bundle carries files only"
            )));
        }
        match kind.is_dir() {
            true => walk(&entry.path(), &path, out)?,
            false => out.push((path, entry.path())),
        }
    }
    Ok(())
}

/// What runs programs and services for [`Deployer`].
pub trait Host: Sync {
    /// Refuse a service that may not be both stopped and started. Asked for
    /// every service before anything changes.
    fn may_control(&self, service: &str) -> UpdateResult<()>;

    /// Run `program` with `args` in `cwd`, and give its standard output if it
    /// exits with 0.
    fn run(
        &self,
        program: &Path,
        args: &[&str],
        cwd: &Path,
        within: Duration,
    ) -> impl Future<Output = UpdateResult<String>> + Send;

    fn stop(&self, service: &str) -> impl Future<Output = UpdateResult<()>> + Send;

    fn start(&self, service: &str) -> impl Future<Output = UpdateResult<()>> + Send;

    /// Whether `url` answers with a 2xx status within `within`, asking again
    /// until then.
    fn healthy(&self, url: &str, within: Duration) -> impl Future<Output = bool> + Send;
}

/// How an install or a rollback goes.
#[derive(Debug, Clone)]
pub struct DeployOptions {
    /// Stopped before the files change and started after, in this order.
    pub services: Vec<String>,
    /// Run the new program's `migrate`.
    pub migrate: bool,
    /// Asked for a 2xx once the services are started.
    pub health: Option<String>,
    pub health_within: Duration,
    pub probe_within: Duration,
    pub migrate_within: Duration,
    /// How many backups of earlier programs to keep, at least 1.
    pub keep: usize,
}

impl Default for DeployOptions {
    fn default() -> Self {
        Self {
            services: Vec::new(),
            migrate: true,
            health: None,
            health_within: Duration::from_secs(30),
            probe_within: Duration::from_secs(60),
            migrate_within: Duration::from_secs(600),
            keep: 3,
        }
    }
}

/// `system/deploy/current.json`: the bundle in place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
    pub bundle: Bundle,
    /// The framework version the program reported when it was probed.
    pub framework: String,
    /// When it was put in place, in UTC.
    pub installed: String,
    /// The backup holding what it replaced.
    pub backup: String,
}

/// A backup's `deploy.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    /// Whether a program was in place, saved as `program`.
    program: bool,
    /// Each folder the bundle replaced, and whether there was one before.
    folders: Vec<(String, bool)>,
    previous: Option<Installed>,
    installed: Installed,
}

/// A backup of an earlier program, newest first in [`Deployer::backups`].
#[derive(Debug, Clone)]
pub struct Backup {
    /// Relative to the application: `system/Backups/app-<time>`.
    pub name: String,
    /// What was in place before, if it came in a bundle.
    pub previous: Option<Installed>,
    /// What replaced it.
    pub installed: Option<Installed>,
    pub rolled_back: bool,
}

/// What [`Deployer::install`] did.
#[derive(Debug, Clone)]
pub struct Deployed {
    pub installed: Installed,
    /// What `migrate` printed.
    pub migrated: String,
    /// Older backups deleted to keep [`DeployOptions::keep`].
    pub pruned: Vec<String>,
}

/// What [`Deployer::rollback`] did.
#[derive(Debug, Clone)]
pub struct RolledBackDeploy {
    pub backup: String,
    /// What is in place now, if it came in a bundle.
    pub now: Option<Installed>,
    /// What was taken out of place.
    pub was: Installed,
}

/// Puts a bundle in place on this server, and takes it out again.
#[derive(Debug, Clone)]
pub struct Deployer {
    base: PathBuf,
    program: PathBuf,
}

/// A file or folder moved, so that it can be moved back.
type Moves = Vec<(PathBuf, PathBuf)>;

impl Deployer {
    /// `program` is the one being replaced, usually the one running.
    pub fn new(base: impl Into<PathBuf>, program: impl Into<PathBuf>) -> Self {
        Self {
            base: base.into(),
            program: program.into(),
        }
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    /// The bundle in place, if one was installed.
    pub fn current(&self) -> UpdateResult<Option<Installed>> {
        let path = self.base.join(DEPLOY).join(CURRENT);
        match fs::read_to_string(&path) {
            Ok(json) => serde_json::from_str(&json)
                .map(Some)
                .map_err(|e| UpdateError::new(format!("{} cannot be read: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(UpdateError::new(format!("{} cannot be read: {e}", path.display()))),
        }
    }

    /// The backups of earlier programs, newest first.
    pub fn backups(&self) -> UpdateResult<Vec<Backup>> {
        let folder = self.base.join(Updater::BACKUPS);
        let entries = match fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(UpdateError::new(format!("{} cannot be read: {e}", folder.display()))),
        };
        let mut found: Vec<(String, Backup)> = entries
            .filter_map(Result::ok)
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.starts_with(BACKUP_PREFIX))
            .filter_map(|name| {
                let at = backup_stamp(&name)?;
                let dir = folder.join(&name);
                let record: Option<Record> = fs::read_to_string(dir.join(BACKUP_FILE))
                    .ok()
                    .and_then(|json| serde_json::from_str(&json).ok());
                let backup = Backup {
                    name: format!("{}/{name}", Updater::BACKUPS),
                    previous: record.as_ref().and_then(|r| r.previous.clone()),
                    installed: record.map(|r| r.installed),
                    rolled_back: dir.join(ROLLED_BACK).exists(),
                };
                Some((at, backup))
            })
            .collect();
        found.sort_by(|a, b| b.0.cmp(&a.0));
        Ok(found.into_iter().map(|(_, b)| b).collect())
    }

    /// Put the bundle at `archive` in place. See the module's documentation
    /// for the steps; `report` is told each as it happens.
    pub async fn install<H: Host>(
        &self,
        host: &H,
        archive: &Path,
        options: &DeployOptions,
        report: &mut (dyn FnMut(&str) + Send),
    ) -> UpdateResult<Deployed> {
        for service in &options.services {
            host.may_control(service)?;
        }
        let _lock = self.lock()?;
        let at = stamp();
        let incoming = self.base.join(DEPLOY).join(format!("incoming-{at}"));
        let result = self.install_from(host, archive, &incoming, &at, options, report).await;
        let _ = fs::remove_dir_all(&incoming);
        result
    }

    async fn install_from<H: Host>(
        &self,
        host: &H,
        archive: &Path,
        incoming: &Path,
        at: &str,
        options: &DeployOptions,
        report: &mut (dyn FnMut(&str) + Send),
    ) -> UpdateResult<Deployed> {
        let bundle = open(archive, incoming)?;
        report(&format!(
            "{} checked: {} files{}",
            archive
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            bundle.files.len(),
            bundle.label.as_ref().map_or_else(String::new, |l| format!(", \"{l}\"")),
        ));

        let program = incoming.join(&bundle.binary);
        executable(&program)?;
        let printed = host
            .run(&program, &["deploy:probe"], &self.base, options.probe_within)
            .await
            .map_err(|e| UpdateError::new(format!("The new program does not run here, so nothing changed: {e}")))?;
        let framework = probed(&printed)?;
        report(&format!(
            "The new program runs here with this server's settings (framework {framework})."
        ));

        let previous = self.current()?;
        let backup_name = format!("{}/{BACKUP_PREFIX}{at}", Updater::BACKUPS);
        let backup = self.base.join(&backup_name);
        let installed = Installed {
            bundle: bundle.clone(),
            framework,
            installed: jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
            backup: backup_name.clone(),
        };

        self.stop_all(host, &options.services, report).await?;
        let mut folders = Vec::new();
        let mut moves: Moves = Vec::new();
        for folder in &bundle.folders {
            let here = self.base.join(folder);
            let existed = here.exists();
            folders.push((folder.clone(), existed));
            if existed {
                moves.push((here.clone(), backup.join(folder)));
            }
            let new = incoming.join(folder);
            if new.exists() {
                moves.push((new, here));
            }
        }
        let had_program = self.program.exists();
        if had_program {
            moves.push((self.program.clone(), backup.join(SAVED_PROGRAM)));
        }
        moves.push((program, self.program.clone()));
        let record = Record {
            program: had_program,
            folders,
            previous: previous.clone(),
            installed: installed.clone(),
        };
        let written = fs::create_dir_all(&backup)
            .map_err(|e| UpdateError::unwritable(&backup_name, e))
            .and_then(|()| put(&backup.join(BACKUP_FILE), &json(&record)));
        if let Err(e) = written {
            let _ = fs::remove_dir_all(&backup);
            return Err(self.start_after(host, &options.services, e, report).await);
        }
        if let Err(e) = carry_out(&moves) {
            let _ = fs::remove_dir_all(&backup);
            return Err(self.start_after(host, &options.services, e, report).await);
        }
        report(&format!(
            "The new program is in place; the previous one is in {backup_name}."
        ));

        let mut migrated = String::new();
        if options.migrate {
            match host
                .run(&self.program, &["migrate"], &self.base, options.migrate_within)
                .await
            {
                Ok(output) => {
                    let ran = output.lines().filter(|l| l.starts_with("migrated ")).count();
                    report(&format!("migrate ran {ran} migration(s)."));
                    migrated = output;
                }
                Err(e) => {
                    let why = UpdateError::new(format!(
                        "migrate failed: {e}. The previous program is back. Migrations are each run in a \
                         transaction where the database allows, so check migrate:status."
                    ));
                    return Err(self.put_back(host, options, &moves, &backup, why, report).await);
                }
            }
        }

        for (started, service) in options.services.iter().enumerate() {
            if let Err(e) = host.start(service).await {
                let why = UpdateError::new(format!(
                    "{service} did not start with the new program: {e}. The previous program is back{}.",
                    if options.migrate {
                        "; the migrations it ran stay"
                    } else {
                        ""
                    }
                ));
                let running = &options.services[..started];
                return Err(self
                    .put_back_running(host, options, running, &moves, &backup, why, report)
                    .await);
            }
            report(&format!("started {service}"));
        }

        if let Some(url) = &options.health {
            if !host.healthy(url, options.health_within).await {
                let why = UpdateError::new(format!(
                    "{url} did not answer with a 2xx within {} s. The previous program is back{}.",
                    options.health_within.as_secs(),
                    if options.migrate {
                        "; the migrations it ran stay"
                    } else {
                        ""
                    }
                ));
                return Err(self
                    .put_back_running(host, options, &options.services, &moves, &backup, why, report)
                    .await);
            }
            report(&format!("{url} answers."));
        }

        put(&self.base.join(DEPLOY).join(CURRENT), &json(&installed))?;
        let pruned = self.prune(options.keep.max(1));
        Ok(Deployed {
            installed,
            migrated,
            pruned,
        })
    }

    /// Put the newest backup not yet rolled back in place again. The database
    /// is not touched: migrations the newer program ran stay.
    pub async fn rollback<H: Host>(
        &self,
        host: &H,
        options: &DeployOptions,
        report: &mut (dyn FnMut(&str) + Send),
    ) -> UpdateResult<RolledBackDeploy> {
        for service in &options.services {
            host.may_control(service)?;
        }
        let _lock = self.lock()?;
        let latest = self
            .backups()?
            .into_iter()
            .find(|b| !b.rolled_back && b.installed.is_some())
            .ok_or_else(|| UpdateError::new("There is no deploy to roll back."))?;
        let backup = self.base.join(&latest.name);
        let record: Record = fs::read_to_string(backup.join(BACKUP_FILE))
            .ok()
            .and_then(|json| serde_json::from_str(&json).ok())
            .ok_or_else(|| UpdateError::new(format!("{}/{BACKUP_FILE} cannot be read", latest.name)))?;
        if record.program && !backup.join(SAVED_PROGRAM).is_file() {
            return Err(UpdateError::new(format!("{} holds no program", latest.name)));
        }
        let undone = backup.join(UNDONE);
        let mut moves: Moves = Vec::new();
        for (folder, existed) in &record.folders {
            if !FOLDERS.contains(&folder.as_str()) {
                return Err(UpdateError::new(format!(
                    "{}/{BACKUP_FILE} names \"{folder}\"",
                    latest.name
                )));
            }
            let here = self.base.join(folder);
            if here.exists() {
                moves.push((here.clone(), undone.join(folder)));
            }
            if *existed {
                moves.push((backup.join(folder), here));
            }
        }
        if self.program.exists() {
            moves.push((self.program.clone(), undone.join(SAVED_PROGRAM)));
        }
        if record.program {
            moves.push((backup.join(SAVED_PROGRAM), self.program.clone()));
        }

        self.stop_all(host, &options.services, report).await?;
        if let Err(e) = carry_out(&moves) {
            return Err(self.start_after(host, &options.services, e, report).await);
        }
        put(&backup.join(ROLLED_BACK), "rolled back\n")?;
        let current = self.base.join(DEPLOY).join(CURRENT);
        match &record.previous {
            Some(previous) => put(&current, &json(previous))?,
            None => {
                let _ = fs::remove_file(&current);
            }
        }
        report(&format!("The program from before is back, from {}.", latest.name));
        for service in &options.services {
            host.start(service)
                .await
                .map_err(|e| UpdateError::new(format!("The files are back, but {service} did not start: {e}")))?;
            report(&format!("started {service}"));
        }
        if let Some(url) = &options.health
            && !host.healthy(url, options.health_within).await
        {
            return Err(UpdateError::new(format!(
                "The program from before is back, but {url} did not answer with a 2xx."
            )));
        }
        Ok(RolledBackDeploy {
            backup: latest.name,
            now: record.previous,
            was: record.installed,
        })
    }

    async fn stop_all<H: Host>(
        &self,
        host: &H,
        services: &[String],
        report: &mut (dyn FnMut(&str) + Send),
    ) -> UpdateResult<()> {
        for (stopped, service) in services.iter().enumerate() {
            if let Err(e) = host.stop(service).await {
                let why = UpdateError::new(format!("{service} did not stop, so nothing changed: {e}"));
                return Err(self.start_after(host, &services[..stopped], why, report).await);
            }
            report(&format!("stopped {service}"));
        }
        Ok(())
    }

    /// Start `services` again after `why`, and give `why` back with whatever
    /// failed on the way.
    async fn start_after<H: Host>(
        &self,
        host: &H,
        services: &[String],
        why: UpdateError,
        report: &mut (dyn FnMut(&str) + Send),
    ) -> UpdateError {
        let mut failed = Vec::new();
        for service in services {
            match host.start(service).await {
                Ok(()) => report(&format!("started {service}")),
                Err(e) => failed.push(format!("{service} did not start again: {e}")),
            }
        }
        match failed.is_empty() {
            true => why,
            false => UpdateError::new(format!("{why} {}", failed.join("; "))),
        }
    }

    /// The new program is running as `running`: stop those, then put back.
    #[allow(clippy::too_many_arguments)]
    async fn put_back_running<H: Host>(
        &self,
        host: &H,
        options: &DeployOptions,
        running: &[String],
        moves: &Moves,
        backup: &Path,
        why: UpdateError,
        report: &mut (dyn FnMut(&str) + Send),
    ) -> UpdateError {
        let mut failed = Vec::new();
        for service in running.iter().rev() {
            if let Err(e) = host.stop(service).await {
                failed.push(format!("{service} did not stop: {e}"));
            }
        }
        let why = match failed.is_empty() {
            true => why,
            false => UpdateError::new(format!("{why} {}", failed.join("; "))),
        };
        self.put_back(host, options, moves, backup, why, report).await
    }

    /// Move the previous files back, delete the backup that held them, and
    /// start the services with the previous program.
    async fn put_back<H: Host>(
        &self,
        host: &H,
        options: &DeployOptions,
        moves: &Moves,
        backup: &Path,
        why: UpdateError,
        report: &mut (dyn FnMut(&str) + Send),
    ) -> UpdateError {
        let reversed: Moves = moves
            .iter()
            .rev()
            .map(|(from, to)| (to.clone(), from.clone()))
            .collect();
        if let Err(e) = carry_out(&reversed) {
            return UpdateError::new(format!(
                "{why} Putting the previous program back failed as well: {e}. It is in {}; run deploy:rollback.",
                backup.display()
            ));
        }
        let _ = fs::remove_dir_all(backup);
        self.start_after(host, &options.services, why, report).await
    }

    /// Delete all but the newest `keep` backups of programs.
    fn prune(&self, keep: usize) -> Vec<String> {
        let mut pruned = Vec::new();
        for backup in self.backups().unwrap_or_default().into_iter().skip(keep) {
            if fs::remove_dir_all(self.base.join(&backup.name)).is_ok() {
                pruned.push(backup.name);
            }
        }
        pruned
    }

    /// One install or rollback at a time.
    fn lock(&self) -> UpdateResult<fs::File> {
        let folder = self.base.join(DEPLOY);
        fs::create_dir_all(&folder).map_err(|e| UpdateError::unwritable(&folder.display().to_string(), e))?;
        let path = folder.join(".lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| UpdateError::unwritable(&path.display().to_string(), e))?;
        file.try_lock()
            .map_err(|_| UpdateError::new("Another deploy:install or deploy:rollback is running."))?;
        Ok(file)
    }
}

fn json(value: &impl Serialize) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default() + "\n"
}

/// Check `archive` against the `.sha256` beside it, unpack it into
/// `incoming`, and check every file against its `bundle.json`.
fn open(archive: &Path, incoming: &Path) -> UpdateResult<Bundle> {
    let name = archive.display().to_string();
    let sum = sibling(archive, ".sha256");
    let text = fs::read_to_string(&sum).map_err(|_| {
        UpdateError::new(format!(
            "{} is not beside {name}: deploy:bundle writes it, and it travels with the bundle",
            sum.display()
        ))
    })?;
    verify_file(archive, &text)?;
    extract(archive, incoming)?;
    let list = incoming.join(BUNDLE_FILE);
    let json = fs::read_to_string(&list).map_err(|_| UpdateError::new(format!("{name} has no {BUNDLE_FILE}")))?;
    let bundle = Bundle::from_json(&json)?;
    let mut found = Vec::new();
    for top in fs::read_dir(incoming).map_err(|e| UpdateError::unwritable(&incoming.display().to_string(), e))? {
        let top = top.map_err(|e| UpdateError::unwritable(&incoming.display().to_string(), e))?;
        let top_name = top.file_name().to_string_lossy().into_owned();
        match top.path().is_dir() {
            true => walk(&top.path(), &top_name, &mut found)?,
            false if top_name == BUNDLE_FILE => {}
            false => found.push((top_name, top.path())),
        }
    }
    let listed: BTreeSet<&String> = bundle.files.keys().collect();
    let present: BTreeSet<&String> = found.iter().map(|(p, _)| p).collect();
    if let Some(extra) = present.difference(&listed).next() {
        return Err(UpdateError::new(format!(
            "{name} holds {extra}, which its {BUNDLE_FILE} does not list"
        )));
    }
    if let Some(missing) = listed.difference(&present).next() {
        return Err(UpdateError::new(format!(
            "{name} lacks {missing}, which its {BUNDLE_FILE} lists"
        )));
    }
    for (path, file) in &found {
        let hash = hash_file(file).map_err(|e| UpdateError::new(format!("{path} cannot be read: {e}")))?;
        if Some(&hash) != bundle.files.get(path) {
            return Err(UpdateError::checksum(path));
        }
    }
    Ok(bundle)
}

/// The framework version in what `deploy:probe` printed: a JSON line.
fn probed(printed: &str) -> UpdateResult<String> {
    printed
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .find_map(|value| value.get("framework")?.as_str().map(str::to_owned))
        .ok_or_else(|| {
            UpdateError::new(
                "The new program did not answer deploy:probe, so it is not a LYNX application of this kind",
            )
        })
}

#[cfg(unix)]
fn executable(path: &Path) -> UpdateResult<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .map_err(|e| UpdateError::unwritable(&path.display().to_string(), e))
}

#[cfg(not(unix))]
fn executable(_: &Path) -> UpdateResult<()> {
    Ok(())
}

/// Make every move in order. When one fails, move back those made, and say
/// what failed.
fn carry_out(moves: &Moves) -> UpdateResult<()> {
    for (done, (from, to)) in moves.iter().enumerate() {
        if let Err(e) = move_path(from, to) {
            let mut why = format!("{} could not be moved to {}: {e}", from.display(), to.display());
            for (from, to) in moves[..done].iter().rev() {
                if let Err(e) = move_path(to, from) {
                    why.push_str(&format!("; and {} could not be moved back: {e}", to.display()));
                }
            }
            return Err(UpdateError::new(why));
        }
    }
    Ok(())
}

/// Rename, or copy and delete when the two are on different filesystems.
fn move_path(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    if to.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} is in the way", to.display()),
        ));
    }
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) if !from.exists() => Err(e),
        Err(_) => {
            copy_tree(from, to)?;
            match from.is_dir() {
                true => fs::remove_dir_all(from),
                false => fs::remove_file(from),
            }
        }
    }
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    if from.is_dir() {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
        return Ok(());
    }
    let temporary = sibling(to, ".lynx-update");
    fs::copy(from, &temporary)?;
    fs::rename(&temporary, to)
}
