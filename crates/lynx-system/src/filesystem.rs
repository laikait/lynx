//! The server's own directories, inside what a policy allows: backups, logs,
//! a web server's configuration. Not the application's storage, which is
//! `lynx-storage`.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::json;

use crate::audit::{Audit, Outcome, context};
use crate::error::{SystemError, SystemResult, failed, invalid, refused};

/// Where on the server the application may read, and where it may write;
/// `system.filesystem.read` and `.write`.
///
/// ```ignore
/// let policy = FilesystemPolicy::none().allow_read("/var/log/nginx")?.allow_write("/srv/backups")?;
/// ```
///
/// **Denied unless inside an allowed root.** A write root may also be read.
/// The root of a filesystem, `/` or `C:/`, cannot be allowed: a policy that
/// allowed it would be no policy.
///
/// [`resolve`](Self::resolve) is the only way a path becomes one to act on,
/// and it is strict on purpose:
///
/// 1. The path is absolute, with no NUL byte. There is no base directory to
///    be relative to.
/// 2. **Any `..` segment is refused**, even one that would land back inside a
///    root: the honest version of such a path has no `..`.
/// 3. The longest part of the path that exists is resolved, following every
///    symbolic link in it. What does not exist yet is appended unchanged: it
///    cannot contain a link, because it does not exist.
/// 4. That real path must be inside a real root. So a link inside
///    `/srv/backups` that points at `/etc` resolves to `/etc`, and is refused.
///    A link whose target is missing cannot be checked, and is refused too.
///
/// On Windows the comparison ignores case, as the filesystem does.
///
/// **What this cannot promise:** between resolving and acting, another
/// process that can write inside the root could replace a directory with a
/// link. A root should be a directory only the application writes to.
#[derive(Clone, Debug, Default)]
pub struct FilesystemPolicy {
    /// The root as given, normalised, and whether it may be written.
    roots: Vec<(String, bool)>,
}

impl FilesystemPolicy {
    pub fn none() -> Self {
        Self::default()
    }

    pub fn allow_read(mut self, root: &str) -> SystemResult<Self> {
        let root = check_root(root)?;
        if !self.roots.iter().any(|(r, _)| same(r, &root)) {
            self.roots.push((root, false));
        }
        Ok(self)
    }

    pub fn allow_write(mut self, root: &str) -> SystemResult<Self> {
        let root = check_root(root)?;
        self.roots.retain(|(r, _)| !same(r, &root));
        self.roots.push((root, true));
        Ok(self)
    }

    /// Each root, and whether it may be written.
    pub fn roots(&self) -> impl Iterator<Item = (&str, bool)> {
        self.roots.iter().map(|(r, w)| (r.as_str(), *w))
    }

    /// The real path to act on, or why there is none.
    ///
    /// With `follow_last_link` false, only the directory is resolved and the
    /// last segment is kept as named: deleting or moving a link acts on the
    /// link, not on whatever it points at.
    pub fn resolve(&self, path: &str, writing: bool, follow_last_link: bool) -> SystemResult<PathBuf> {
        let mut segments = segments(path)?;
        let resolved = match (follow_last_link, segments.len() > 1) {
            (false, true) => {
                let last = segments.pop().unwrap_or_default();
                format!("{}/{last}", real(path, &segments)?)
            }
            _ => real(path, &segments)?,
        };
        self.check(path, &resolved, writing)?;
        Ok(PathBuf::from(resolved))
    }

    /// Whether a resolved path is one of the roots itself.
    pub fn is_root(&self, resolved: &Path) -> bool {
        let Some(resolved) = resolved.to_str() else {
            return false;
        };
        self.roots
            .iter()
            .filter_map(|(root, _)| canonical(Path::new(root)))
            .any(|root| same(&root, resolved))
    }

    fn check(&self, path: &str, resolved: &str, writing: bool) -> SystemResult<()> {
        let mut read_only = false;
        for (root, writable) in &self.roots {
            let Some(root) = canonical(Path::new(root)) else {
                continue;
            };
            if !contains(&root, resolved) {
                continue;
            }
            if writing && !writable {
                // Another root may allow writing to the same place.
                read_only = true;
                continue;
            }
            return Ok(());
        }
        Err(match read_only {
            true => refused(format!(
                "\"{path}\" is inside a root the filesystem policy allows reading, not writing"
            )),
            false => outside(path),
        })
    }
}

fn outside(path: &str) -> SystemError {
    refused(format!(
        "\"{path}\" is not inside any root the filesystem policy allows, once symbolic links are followed"
    ))
}

fn check_root(root: &str) -> SystemResult<String> {
    let segments = segments(root)?;
    if segments.is_empty() || (segments.len() == 1 && is_drive(&segments[0])) {
        return Err(invalid(format!(
            "\"{root}\" is the root of a filesystem, and allowing it would allow everything. \
             Allow the directories the application needs."
        )));
    }
    Ok(join(&segments))
}

/// An absolute path as its segments. On Windows the first is a drive (`C:`).
fn segments(path: &str) -> SystemResult<Vec<String>> {
    if path.contains('\0') {
        return Err(invalid("the path contains a NUL byte, which no filesystem path can"));
    }
    let absolute = match cfg!(windows) {
        true => {
            let bytes = path.as_bytes();
            bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\')
        }
        false => path.starts_with('/'),
    };
    if !absolute {
        return Err(invalid(format!(
            "\"{path}\" is not an absolute path. System filesystem operations take absolute paths only."
        )));
    }
    let separators: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    let mut segments = Vec::new();
    for segment in path.split(separators) {
        match segment {
            ".." => {
                return Err(invalid(format!(
                    "\"{path}\" contains a \"..\" segment. Parent references are refused outright, \
                     even when they would stay inside an allowed root: say the path you mean."
                )));
            }
            "" | "." => {}
            segment => segments.push(segment.to_owned()),
        }
    }
    Ok(segments)
}

fn is_drive(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn join(segments: &[String]) -> String {
    match segments.first() {
        Some(drive) if is_drive(drive) && segments.len() == 1 => format!("{drive}/"),
        Some(drive) if is_drive(drive) => segments.join("/"),
        _ => format!("/{}", segments.join("/")),
    }
}

/// The existing part through the filesystem, links followed; the rest
/// appended.
fn real(path: &str, segments: &[String]) -> SystemResult<String> {
    let mut existing = segments.len();
    while existing > 0 && fs::symlink_metadata(join(&segments[..existing])).is_err() {
        existing -= 1;
    }
    let base = join(&segments[..existing]);
    let Some(mut resolved) = canonical(Path::new(&base)) else {
        let link = fs::symlink_metadata(&base).is_ok_and(|m| m.file_type().is_symlink());
        return Err(match link {
            true => refused(format!(
                "\"{path}\" passes through a symbolic link whose target does not exist, \
                 so where it leads cannot be checked"
            )),
            false => outside(path),
        });
    };
    for segment in &segments[existing..] {
        resolved.push('/');
        resolved.push_str(segment);
    }
    Ok(resolved)
}

/// A real path with `/` separators and no trailing one, so that `/` is ""
/// and `C:\` is "C:". `None` when it does not resolve, or is not UTF-8.
fn canonical(path: &Path) -> Option<String> {
    let real = fs::canonicalize(path).ok()?;
    let real = real.to_str()?;
    // Windows answers with a verbatim path: \\?\C:\dir.
    let real = real.strip_prefix(r"\\?\").unwrap_or(real);
    let real = match cfg!(windows) {
        true => real.replace('\\', "/"),
        false => real.to_owned(),
    };
    Some(real.trim_end_matches('/').to_owned())
}

fn contains(root: &str, path: &str) -> bool {
    same(root, path) || fold(path).starts_with(&format!("{}/", fold(root)))
}

fn same(a: &str, b: &str) -> bool {
    fold(a) == fold(b)
}

fn fold(path: &str) -> String {
    match cfg!(windows) {
        true => path.to_lowercase(),
        false => path.to_owned(),
    }
}

/// What a path is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    File,
    Directory,
    /// A device, a socket, a pipe.
    Other,
}

/// What a path on the server was when it was inspected.
#[derive(Clone, Debug)]
pub struct FileInfo {
    /// The real path, after symbolic links.
    pub path: PathBuf,
    pub kind: FileKind,
    /// Bytes; 0 for a directory.
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// The permission bits, 0 to 0777; `None` on Windows.
    pub permissions: Option<u32>,
    /// The numeric owner and group; `None` on Windows.
    pub owner: Option<u32>,
    pub group: Option<u32>,
}

impl FileInfo {
    pub fn is_file(&self) -> bool {
        self.kind == FileKind::File
    }

    pub fn is_directory(&self) -> bool {
        self.kind == FileKind::Directory
    }

    /// The permissions as an operator reads them: "0644".
    pub fn mode(&self) -> Option<String> {
        self.permissions.map(|p| format!("{p:04o}"))
    }
}

/// Files and directories on the server, inside what a [`FilesystemPolicy`]
/// allows.
///
/// ```ignore
/// files.create_directory("/srv/backups/2026-09", 0o775, true).await?;
/// files.write("/srv/backups/2026-09/manifest.json", json, false).await?;
/// files.inspect("/srv/backups/2026-09/manifest.json").await?.size;
/// files.delete("/srv/backups/2025-01", true).await?;
/// ```
///
/// **Every path goes through [`FilesystemPolicy::resolve`] first**, reading
/// or writing, source and destination.
///
/// **Nothing is replaced unless asked.** `write`, `copy` and `rename` refuse
/// an existing destination without `overwrite`, and never replace a
/// directory. `write` is atomic: the contents go to a new file beside the
/// target and are renamed into place, so a reader sees the old file or the
/// new one, never half of one.
///
/// **Deleting does not follow links.** A recursive delete removes a symbolic
/// link inside the tree as a link and never descends into what it points at,
/// and an allowed root cannot be deleted or moved.
///
/// Every change and refusal is audited (`system.filesystem.changed`,
/// `.refused`, `.failed`), with the size of what was written, never its
/// contents. Reading is not audited. Changing permissions or ownership is
/// [`PermissionManager`](crate::PermissionManager)'s.
#[derive(Clone)]
pub struct SystemFilesystem {
    policy: FilesystemPolicy,
    audit: Audit,
    enabled: bool,
}

impl SystemFilesystem {
    pub fn new(policy: FilesystemPolicy) -> Self {
        Self {
            policy,
            audit: Audit::none(),
            enabled: true,
        }
    }

    pub fn audit(mut self, audit: Audit) -> Self {
        self.audit = audit;
        self
    }

    /// `system.enabled`: false refuses everything, reading too.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn policy(&self) -> &FilesystemPolicy {
        &self.policy
    }

    pub async fn exists(&self, path: &str) -> SystemResult<bool> {
        self.read_only(path, |resolved| Ok(fs::symlink_metadata(resolved).is_ok()))
            .await
    }

    pub async fn inspect(&self, path: &str) -> SystemResult<FileInfo> {
        let shown = path.to_owned();
        self.read_only(path, move |resolved| {
            let metadata = fs::metadata(&resolved).map_err(|_| not_found(&shown))?;
            let kind = match (metadata.is_dir(), metadata.is_file()) {
                (true, _) => FileKind::Directory,
                (_, true) => FileKind::File,
                _ => FileKind::Other,
            };
            let (permissions, owner, group) = ownership(&metadata);
            Ok(FileInfo {
                size: if kind == FileKind::Directory { 0 } else { metadata.len() },
                modified: metadata.modified().ok(),
                path: resolved,
                kind,
                permissions,
                owner,
                group,
            })
        })
        .await
    }

    /// The names in a directory, sorted.
    pub async fn list(&self, directory: &str) -> SystemResult<Vec<String>> {
        let shown = directory.to_owned();
        self.read_only(directory, move |resolved| {
            match fs::metadata(&resolved) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Err(not_a_directory(&shown)),
                Err(_) => return Err(not_found(&shown)),
            }
            let entries = fs::read_dir(&resolved).map_err(|_| could_not("list", &shown))?;
            let mut names = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|_| could_not("list", &shown))?;
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
            names.sort();
            Ok(names)
        })
        .await
    }

    /// Creates the directory; one that already exists is left as it is.
    /// `permissions` (0 to 0777) applies on Unix, less the umask.
    pub async fn create_directory(&self, path: &str, permissions: u32, recursive: bool) -> SystemResult<()> {
        let (policy, shown) = (self.policy.clone(), path.to_owned());
        let change = move || {
            if permissions > 0o777 {
                return Err(invalid(format!(
                    "permissions {permissions:04o} are not usable here. They are 0 to 0777; \
                     setuid, setgid and sticky bits are refused."
                )));
            }
            let resolved = policy.resolve(&shown, true, true)?;
            match fs::metadata(&resolved) {
                Ok(m) if m.is_dir() => return Ok(()),
                Ok(_) => return Err(not_a_directory(&shown)),
                Err(_) => {}
            }
            let mut builder = fs::DirBuilder::new();
            builder.recursive(recursive);
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, permissions);
            match builder.create(&resolved) {
                Ok(()) => Ok(()),
                Err(_) if resolved.is_dir() => Ok(()),
                Err(_) => match resolved.parent().is_some_and(Path::is_dir) {
                    true => Err(could_not("create the directory", &shown)),
                    false => Err(not_found(parent(&shown))),
                },
            }
        };
        self.change("create_directory", path, None, json!({}), change).await
    }

    pub async fn write(&self, path: &str, contents: impl Into<Vec<u8>>, overwrite: bool) -> SystemResult<()> {
        let contents = contents.into();
        let (policy, shown) = (self.policy.clone(), path.to_owned());
        // The size, never the contents.
        let details = json!({"bytes": contents.len()});
        let change = move || {
            let resolved = policy.resolve(&shown, true, true)?;
            check_destination(&resolved, &shown, overwrite)?;
            let directory = resolved.parent().filter(|d| d.is_dir());
            let directory = directory.ok_or_else(|| not_found(parent(&shown)))?;
            write_atomically(directory, &resolved, &contents).map_err(|_| could_not("write", &shown))
        };
        self.change("write", path, None, details, change).await
    }

    /// A file, not a directory.
    pub async fn copy(&self, from: &str, to: &str, overwrite: bool) -> SystemResult<()> {
        let (policy, source_shown, shown) = (self.policy.clone(), from.to_owned(), to.to_owned());
        let change = move || {
            let source = policy.resolve(&source_shown, false, true)?;
            match fs::metadata(&source) {
                Ok(m) if m.is_file() => {}
                Ok(_) => return Err(failed(format!("\"{source_shown}\" is not a regular file"))),
                Err(_) => return Err(not_found(&source_shown)),
            }
            let destination = policy.resolve(&shown, true, true)?;
            check_destination(&destination, &shown, overwrite)?;
            fs::copy(&source, &destination)
                .map(drop)
                .map_err(|_| could_not("copy to", &shown))
        };
        self.change("copy", to, Some(from), json!({}), change).await
    }

    /// Moves a file or a directory. The source's root must allow writing too:
    /// moving deletes it there.
    pub async fn rename(&self, from: &str, to: &str, overwrite: bool) -> SystemResult<()> {
        let (policy, source_shown, shown) = (self.policy.clone(), from.to_owned(), to.to_owned());
        let change = move || {
            let source = policy.resolve(&source_shown, true, false)?;
            if fs::symlink_metadata(&source).is_err() {
                return Err(not_found(&source_shown));
            }
            if policy.is_root(&source) {
                return Err(is_root(&source_shown));
            }
            let destination = policy.resolve(&shown, true, true)?;
            check_destination(&destination, &shown, overwrite)?;
            fs::rename(&source, &destination).map_err(|_| could_not("move to", &shown))
        };
        self.change("move", to, Some(from), json!({}), change).await
    }

    /// A file, a link, or a directory: empty unless `recursive`.
    pub async fn delete(&self, path: &str, recursive: bool) -> SystemResult<()> {
        let (policy, shown) = (self.policy.clone(), path.to_owned());
        let change = move || {
            let resolved = policy.resolve(&shown, true, false)?;
            let metadata = fs::symlink_metadata(&resolved).map_err(|_| not_found(&shown))?;
            if policy.is_root(&resolved) {
                return Err(is_root(&shown));
            }
            if !metadata.is_dir() {
                return remove_entry(&resolved).map_err(|_| could_not("delete", &shown));
            }
            let empty = fs::read_dir(&resolved)
                .map_err(|_| could_not("delete", &shown))?
                .next()
                .is_none();
            if !empty && !recursive {
                return Err(failed(format!(
                    "\"{shown}\" is a directory that is not empty. Delete it recursively to delete what is in it."
                )));
            }
            // Removes a link inside the tree as a link, never what it points at.
            fs::remove_dir_all(&resolved).map_err(|_| could_not("delete", &shown))
        };
        self.change("delete", path, None, json!({"recursive": recursive}), change)
            .await
    }

    async fn read_only<T: Send + 'static>(
        &self,
        path: &str,
        read: impl FnOnce(PathBuf) -> SystemResult<T> + Send + 'static,
    ) -> SystemResult<T> {
        if !self.enabled {
            return Err(SystemError::Disabled);
        }
        let (policy, path) = (self.policy.clone(), path.to_owned());
        blocking(move || read(policy.resolve(&path, false, true)?)).await
    }

    /// Runs a change, and records how it went.
    async fn change(
        &self,
        operation: &str,
        target: &str,
        source: Option<&str>,
        details: serde_json::Value,
        change: impl FnOnce() -> SystemResult<()> + Send + 'static,
    ) -> SystemResult<()> {
        let result = match self.enabled {
            true => blocking(change).await,
            false => Err(SystemError::Disabled),
        };
        let mut record = context([("operation", json!(operation)), ("source", json!(source))]);
        if let serde_json::Value::Object(details) = details {
            record.extend(details);
        }
        let (event, outcome) = outcome("system.filesystem", &result);
        self.audit.record(&event, outcome, Some(target), record).await;
        result
    }
}

/// The audit event and outcome for a result: `<prefix>.changed`, `.refused`
/// when a rule said no, or `.failed`.
pub(crate) fn outcome(prefix: &str, result: &SystemResult<()>) -> (String, Outcome) {
    let (suffix, outcome) = match result {
        Ok(()) => ("changed", Outcome::Succeeded),
        Err(SystemError::NotFound(_) | SystemError::Failed(_)) => ("failed", Outcome::Failed),
        Err(_) => ("refused", Outcome::Refused),
    };
    (format!("{prefix}.{suffix}"), outcome)
}

/// Filesystem work off the async threads: a recursive delete can take a while.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> SystemResult<T> + Send + 'static,
) -> SystemResult<T> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|_| Err(failed("a filesystem operation stopped unexpectedly")))
}

fn check_destination(resolved: &Path, shown: &str, overwrite: bool) -> SystemResult<()> {
    let existing = fs::metadata(resolved);
    if existing.as_ref().is_ok_and(fs::Metadata::is_dir) || (existing.is_ok() && !overwrite) {
        return Err(failed(format!(
            "\"{shown}\" already exists. Ask to overwrite to replace a file; a directory is never replaced."
        )));
    }
    Ok(())
}

/// To a new file beside the target, then renamed over it: a reader sees the
/// old file or the new one, never half of one.
fn write_atomically(directory: &Path, target: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|_| std::io::Error::other("no randomness"))?;
    let name: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let temporary = directory.join(format!(".write-{name}"));
    let written = (|| {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, target)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// A file or a link. On Windows a link to a directory goes with `remove_dir`.
fn remove_entry(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => fs::remove_dir(path).map_err(|_| error),
        other => other,
    }
}

#[cfg(unix)]
fn ownership(metadata: &fs::Metadata) -> (Option<u32>, Option<u32>, Option<u32>) {
    use std::os::unix::fs::MetadataExt;
    (
        Some(metadata.mode() & 0o777),
        Some(metadata.uid()),
        Some(metadata.gid()),
    )
}

#[cfg(not(unix))]
fn ownership(_: &fs::Metadata) -> (Option<u32>, Option<u32>, Option<u32>) {
    (None, None, None)
}

/// The directory part of a path as it was given.
fn parent(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    match trimmed.rfind(['/', '\\']) {
        Some(0) => "/",
        Some(at) => &trimmed[..at],
        None => path,
    }
}

fn not_found(path: &str) -> SystemError {
    SystemError::NotFound(format!("\"{path}\" does not exist"))
}

fn not_a_directory(path: &str) -> SystemError {
    failed(format!("\"{path}\" is not a directory"))
}

fn is_root(path: &str) -> SystemError {
    refused(format!(
        "\"{path}\" is an allowed root itself, which is not deleted or moved through the policy that allows it"
    ))
}

fn could_not(operation: &str, path: &str) -> SystemError {
    failed(format!(
        "could not {operation} \"{path}\". Check that the directory exists and this process may write to it."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_absolute_without_parent_references() {
        let policy = FilesystemPolicy::none();
        for path in ["relative/x", "", "x\0y"] {
            assert!(
                matches!(policy.resolve(path, false, true), Err(SystemError::Invalid(_))),
                "{path:?}"
            );
        }
        let absolute = if cfg!(windows) { "C:/srv/../etc" } else { "/srv/../etc" };
        assert!(matches!(
            policy.resolve(absolute, false, true),
            Err(SystemError::Invalid(_))
        ));
    }

    #[test]
    fn a_filesystem_root_cannot_be_allowed() {
        for root in ["/", "//", "/."] {
            if !cfg!(windows) {
                assert!(FilesystemPolicy::none().allow_write(root).is_err(), "{root}");
            }
        }
        if cfg!(windows) {
            for root in ["C:/", "c:\\", "D:/."] {
                assert!(FilesystemPolicy::none().allow_read(root).is_err(), "{root}");
            }
        }
    }

    #[test]
    fn segments_join_back() {
        if cfg!(windows) {
            assert_eq!(join(&segments("C:\\a\\.\\b/").unwrap()), "C:/a/b");
        } else {
            assert_eq!(join(&segments("/a/./b//").unwrap()), "/a/b");
        }
        assert_eq!(parent("/a/b"), "/a");
        assert_eq!(parent("/a"), "/");
    }
}
