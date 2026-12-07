use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{UpdateError, UpdateResult};
use crate::manifest::{Manifest, Role, hash_file, hex};
use crate::merge::merge_cargo;
use crate::plan::{Conflict, UpdatePlan};
use crate::{Release, Version};

/// What a backup says the update did: all a rollback needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BackupRecord {
    from: String,
    to: String,
    created: Vec<String>,
    replaced: Vec<String>,
    deleted: Vec<String>,
}

/// What a rollback undid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolledBack {
    /// The version it was at.
    pub from: String,
    /// The version it is at again.
    pub to: String,
    /// The backup it came from, relative to the application.
    pub backup: String,
}

/// Plans, applies and rolls back a framework update in an application's folder.
///
/// ```ignore
/// let plan = updater.plan(&installed, &release)?;
/// if !plan.has_conflicts() {
///     let backup = updater.apply(&plan, &release, false)?;
/// }
/// updater.rollback(None)?;          // the last one, from its backup
/// ```
///
/// **Decided per file, from three hashes:** what the installed release
/// shipped, what the new release ships, and what is on disk. A framework file
/// nobody edited is replaced; one somebody edited is a conflict, and nothing
/// is written while there is one unless the caller forces it. Seed files --
/// `app/`, `modules/`, `templates/`, `lang/`, `config/`, `README.md` -- are the
/// application's: new ones are added, changed ones are written beside the
/// application's copy as `<file>.dist`, and none is ever replaced. A file in no
/// manifest is the application's and is never looked at.
///
/// **Everything that changes is backed up first** into
/// `system/Backups/framework-<from>-to-<to>-<time>/`, with a backup.json saying
/// what was replaced, created and deleted, which is all
/// [`rollback`](Self::rollback) needs.
///
/// The program doing this is already built, so the source it replaces is not
/// what it runs: an update that fails halfway is undone by the same program,
/// and so is one whose new code does not compile.
pub struct Updater {
    base: PathBuf,
}

impl Updater {
    pub const BACKUPS: &'static str = "system/Backups";

    const BACKUP_PREFIX: &'static str = "framework-";

    const BACKUP_FILE: &'static str = "backup.json";

    const ROLLED_BACK: &'static str = ".rolled-back";

    pub fn new(base: impl Into<PathBuf>) -> Self {
        Self { base: base.into() }
    }

    pub fn base(&self) -> &Path {
        &self.base
    }

    /// The installed manifest, or `None` for an application without one.
    pub fn installed(&self) -> UpdateResult<Option<Manifest>> {
        let path = self.path(Manifest::FILE);
        match path.is_file() {
            true => Manifest::read(&path).map(Some),
            false => Ok(None),
        }
    }

    pub fn plan(&self, installed: &Manifest, release: &Release) -> UpdateResult<UpdatePlan> {
        let new = &release.manifest;
        let mut plan = UpdatePlan {
            from: installed.version,
            to: new.version,
            update: Vec::new(),
            add: Vec::new(),
            delete: Vec::new(),
            conflicts: Default::default(),
            seed_add: Vec::new(),
            seed_changed: Vec::new(),
            cargo: None,
            cargo_notes: Vec::new(),
        };
        let mut paths: Vec<&String> = installed.files.keys().chain(new.files.keys()).collect();
        paths.sort();
        paths.dedup();
        for path in paths {
            let role = new.role(path).or_else(|| installed.role(path));
            if role == Some(Role::Merged) {
                continue;
            }
            let was = installed.hash(path);
            let will = new.hash(path);
            let here = self.hash_of(path)?;
            let here = here.as_deref();
            if role == Some(Role::Seed) {
                let Some(will) = will else { continue };
                if was.is_none() && here.is_none() {
                    plan.seed_add.push(path.clone());
                } else if was != Some(will) && here.is_some_and(|h| h != will) {
                    plan.seed_changed.push(path.clone());
                }
                continue;
            }
            match (was, will) {
                (Some(was), Some(will)) => {
                    if will == was || here == Some(will) {
                        continue;
                    }
                    match here {
                        None => _ = plan.conflicts.insert(path.clone(), Conflict::DeletedHere),
                        Some(h) if h == was => plan.update.push(path.clone()),
                        Some(_) => _ = plan.conflicts.insert(path.clone(), Conflict::Edited),
                    }
                }
                (None, Some(will)) => match here {
                    None => plan.add.push(path.clone()),
                    Some(h) if h == will => {}
                    Some(_) => _ = plan.conflicts.insert(path.clone(), Conflict::InTheWay),
                },
                (Some(was), None) => match here {
                    None => {}
                    Some(h) if h == was => plan.delete.push(path.clone()),
                    Some(_) => _ = plan.conflicts.insert(path.clone(), Conflict::RemovedButEdited),
                },
                (None, None) => {}
            }
        }
        self.merge_cargo(installed, new, &mut plan);
        Ok(plan)
    }

    /// Write the plan. With `force`, each conflict is resolved in the
    /// release's favour; the application's copy is in the backup.
    ///
    /// Returns the backup folder, relative to the application.
    pub fn apply(&self, plan: &UpdatePlan, release: &Release, force: bool) -> UpdateResult<String> {
        if let Some(path) = plan.conflicts.keys().next()
            && !force
        {
            return Err(UpdateError::new(format!(
                "{path} was changed here, so nothing was updated. Pass --force to replace it with the release's."
            )));
        }
        for (path, entry) in &release.manifest.files {
            let file = release.path(path);
            if !file.is_file() || hash_file(&file).ok().as_deref() != Some(entry.sha256.as_str()) {
                return Err(UpdateError::invalid_release_file(path));
            }
        }
        self.locked(|| self.apply_plan(plan, release))
    }

    fn apply_plan(&self, plan: &UpdatePlan, release: &Release) -> UpdateResult<String> {
        let installed = self.installed()?;
        if let Some(installed) = &installed
            && installed.version != plan.from
        {
            return Err(UpdateError::version_mismatch(
                &plan.from.to_string(),
                &installed.version.to_string(),
            ));
        }
        let mut write: Vec<String> = plan.update.iter().chain(&plan.add).cloned().collect();
        let mut remove = plan.delete.clone();
        for (path, why) in &plan.conflicts {
            match why {
                Conflict::RemovedButEdited => remove.push(path.clone()),
                _ => write.push(path.clone()),
            }
        }
        let dist: Vec<String> = plan.seed_changed.iter().map(|p| format!("{p}.dist")).collect();

        let mut created = Vec::new();
        let mut replaced = Vec::new();
        for path in write.iter().chain(&dist) {
            match self.path(path).is_file() {
                true => replaced.push(path.clone()),
                false => created.push(path.clone()),
            }
        }
        created.extend(plan.seed_add.iter().cloned());
        match installed {
            Some(_) => replaced.push(Manifest::FILE.to_owned()),
            None => created.push(Manifest::FILE.to_owned()),
        }
        if plan.cargo.is_some() && self.path("Cargo.toml").is_file() {
            replaced.push("Cargo.toml".to_owned());
        }
        replaced.dedup();

        let backup = format!(
            "{}/{}{}-to-{}-{}",
            Self::BACKUPS,
            Self::BACKUP_PREFIX,
            plan.from,
            plan.to,
            stamp()
        );
        let record = BackupRecord {
            from: plan.from.to_string(),
            to: plan.to.to_string(),
            created,
            replaced,
            deleted: remove.clone(),
        };

        // Back up first, all of it: a failure here leaves nothing changed.
        for path in record.replaced.iter().chain(&record.deleted) {
            copy(&self.path(path), &self.path(&format!("{backup}/files/{path}")))?;
        }
        let json = serde_json::to_string_pretty(&record).expect("a backup record is always JSON") + "\n";
        put(&self.path(&format!("{backup}/{}", Self::BACKUP_FILE)), &json)?;

        let written = (|| {
            for path in write.iter().chain(&plan.seed_add) {
                copy(&release.path(path), &self.path(path))?;
            }
            for path in &plan.seed_changed {
                copy(&release.path(path), &self.path(&format!("{path}.dist")))?;
            }
            for path in &remove {
                self.remove(path)?;
            }
            if let Some(cargo) = &plan.cargo {
                put(&self.path("Cargo.toml"), cargo)?;
            }
            put(&self.path(Manifest::FILE), &release.manifest.to_json())
        })();
        if let Err(failure) = written {
            if let Err(restore) = self.restore(&backup, &record) {
                return Err(UpdateError::new(format!(
                    "The update failed ({failure}), and so did putting the files back ({restore}). Run \
                     framework:rollback to restore them from {backup}."
                )));
            }
            return Err(UpdateError::new(format!(
                "The update failed and its changes were rolled back. {failure}"
            )));
        }
        Ok(backup)
    }

    /// Undo the most recent update that has not been rolled back. With
    /// `expected`, only if that is the backup it would use.
    pub fn rollback(&self, expected: Option<&str>) -> UpdateResult<RolledBack> {
        self.locked(|| {
            let backup = self.latest_backup()?.ok_or_else(UpdateError::no_backup)?;
            if let Some(expected) = expected
                && expected != backup
            {
                return Err(UpdateError::not_latest_backup(expected));
            }
            let file = format!("{backup}/{}", Self::BACKUP_FILE);
            let record: BackupRecord = fs::read_to_string(self.path(&file))
                .ok()
                .and_then(|json| serde_json::from_str(&json).ok())
                .ok_or_else(|| UpdateError::unreadable_manifest(&file, "it is not a backup record"))?;
            self.restore(&backup, &record)?;
            Ok(RolledBack {
                from: record.to,
                to: record.from,
                backup,
            })
        })
    }

    fn restore(&self, backup: &str, record: &BackupRecord) -> UpdateResult<()> {
        let restore: Vec<&String> = record.replaced.iter().chain(&record.deleted).collect();
        for path in record.created.iter().chain(restore.iter().copied()) {
            Manifest::assert_safe(path)?;
        }
        for path in &restore {
            let saved = format!("{backup}/files/{path}");
            if !self.path(&saved).is_file() {
                return Err(UpdateError::new(format!("{saved} is missing from the backup")));
            }
        }
        for path in &record.created {
            self.remove(path)?;
        }
        for path in restore {
            copy(&self.path(&format!("{backup}/files/{path}")), &self.path(path))?;
        }
        put(&self.path(&format!("{backup}/{}", Self::ROLLED_BACK)), "rolled back\n")
    }

    /// The newest backup not yet rolled back, relative to the application.
    pub fn latest_backup(&self) -> UpdateResult<Option<String>> {
        let folder = self.path(Self::BACKUPS);
        let entries = match fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(UpdateError::new(format!("{} cannot be read: {e}", folder.display()))),
        };
        let newest = entries
            .filter_map(Result::ok)
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.starts_with(Self::BACKUP_PREFIX))
            .filter(|name| {
                let dir = folder.join(name);
                !dir.join(Self::ROLLED_BACK).exists() && dir.join(Self::BACKUP_FILE).is_file()
            })
            .filter_map(|name| Some((backup_stamp(&name)?, name)))
            .max();
        Ok(newest.map(|(_, name)| format!("{}/{name}", Self::BACKUPS)))
    }

    fn merge_cargo(&self, installed: &Manifest, new: &Manifest, plan: &mut UpdatePlan) {
        let Some(release) = &new.cargo else { return };
        let path = self.path("Cargo.toml");
        if !path.is_file() {
            return;
        }
        let Ok(local) = fs::read_to_string(&path) else {
            plan.cargo_notes
                .push("Cargo.toml cannot be read, so it was left alone: merge the release's by hand.".to_owned());
            return;
        };
        match merge_cargo(&local, installed.cargo.as_deref().unwrap_or(""), release) {
            Ok(merge) => {
                plan.cargo = merge.merged;
                plan.cargo_notes = merge.notes;
            }
            Err(why) => plan
                .cargo_notes
                .push(format!("{why}, so it was left alone: merge the release's by hand.")),
        }
    }

    /// Run `operation` holding the update lock, so that two updates, or an
    /// update and a rollback, never interleave.
    fn locked<T>(&self, operation: impl FnOnce() -> UpdateResult<T>) -> UpdateResult<T> {
        let folder = self.path(Self::BACKUPS);
        fs::create_dir_all(&folder).map_err(|e| UpdateError::unwritable(&folder.display().to_string(), e))?;
        let lock = folder.join(".lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock)
            .map_err(|e| UpdateError::unwritable(&lock.display().to_string(), e))?;
        file.lock()
            .map_err(|e| UpdateError::new(format!("{} cannot be locked: {e}", lock.display())))?;
        let result = operation();
        drop(file);
        result
    }

    fn hash_of(&self, path: &str) -> UpdateResult<Option<String>> {
        let full = self.path(path);
        match full.is_file() {
            true => hash_file(&full)
                .map(Some)
                .map_err(|e| UpdateError::new(format!("{path} cannot be read: {e}"))),
            false => Ok(None),
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.base.join(relative)
    }

    /// Delete a file, then any folder it leaves empty, up to the application.
    fn remove(&self, relative: &str) -> UpdateResult<()> {
        let full = self.path(relative);
        if full.is_file() {
            fs::remove_file(&full).map_err(|e| UpdateError::unwritable(&full.display().to_string(), e))?;
        }
        let mut folder = Path::new(relative).parent();
        while let Some(dir) = folder.filter(|d| !d.as_os_str().is_empty()) {
            if fs::remove_dir(self.base.join(dir)).is_err() {
                break;
            }
            folder = dir.parent();
        }
        Ok(())
    }
}

/// `20261208-101500-123456-1a2b3c4d`: when, to the microsecond, and a few
/// random characters so that two updates never share a folder.
pub(crate) fn stamp() -> String {
    let now = jiff::Timestamp::now();
    let mut random = [0u8; 4];
    // Without randomness the time alone still names it.
    let _ = getrandom::fill(&mut random);
    format!(
        "{}-{:06}-{}",
        now.strftime("%Y%m%d-%H%M%S"),
        now.subsec_microsecond(),
        hex(&random)
    )
}

/// The time part of a backup's name, which orders backups.
pub(crate) fn backup_stamp(name: &str) -> Option<String> {
    let parts: Vec<&str> = name.rsplitn(5, '-').collect();
    let [random, micros, time, date, _] = parts.as_slice() else {
        return None;
    };
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    match digits(date, 8) && digits(time, 6) && digits(micros, 6) && random.len() == 8 {
        true => Some(format!("{date}{time}{micros}")),
        false => None,
    }
}

/// A copy that lands whole, through a temporary file beside it, and keeps
/// the permissions (an executable script stays one).
pub(crate) fn copy(from: &Path, to: &Path) -> UpdateResult<()> {
    let target = to.display().to_string();
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|e| UpdateError::unwritable(&target, e))?;
    }
    let temporary = crate::archive::sibling(to, ".lynx-update");
    let copied = fs::copy(from, &temporary).and_then(|_| fs::rename(&temporary, to));
    if let Err(e) = copied {
        let _ = fs::remove_file(&temporary);
        return Err(UpdateError::unwritable(&target, e));
    }
    Ok(())
}

pub(crate) fn put(path: &Path, contents: &str) -> UpdateResult<()> {
    let target = path.display().to_string();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| UpdateError::unwritable(&target, e))?;
    }
    let temporary = crate::archive::sibling(path, ".lynx-update");
    let written = fs::write(&temporary, contents).and_then(|()| fs::rename(&temporary, path));
    if let Err(e) = written {
        let _ = fs::remove_file(&temporary);
        return Err(UpdateError::unwritable(&target, e));
    }
    Ok(())
}

impl Release {
    /// The release at `root`, which holds its framework.json.
    pub fn open(root: &Path) -> UpdateResult<Self> {
        let file = root.join(Manifest::FILE);
        if !file.is_file() {
            return Err(UpdateError::not_a_release(&root.display().to_string()));
        }
        Ok(Self {
            root: root.to_path_buf(),
            manifest: Manifest::read(&file)?,
        })
    }

    pub fn version(&self) -> Version {
        self.manifest.version
    }

    pub fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }
}
