use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::Version;
use crate::error::{UpdateError, UpdateResult};

/// Whose a file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// The framework's: replaced, added and deleted by an update.
    Owned,
    /// Shipped once, the application's from then on. Added when new, never
    /// replaced; a changed one is written beside the application's as `.dist`.
    Seed,
    /// The workspace `Cargo.toml`, merged key by key with the application's.
    Merged,
}

/// One file of a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub sha256: String,
    pub role: Role,
}

/// What a framework release shipped: every file, its SHA-256, and whose it is.
///
/// ```json
/// {
///   "version": "0.2.0",
///   "cargo": "[workspace]\n...the release's Cargo.toml...",
///   "files": {
///     "crates/lynx-http/src/lib.rs": {"sha256": "...", "role": "owned"},
///     "config/app.toml": {"sha256": "...", "role": "seed"},
///     "Cargo.toml": {"sha256": "...", "role": "merged"}
///   }
/// }
/// ```
///
/// An application is a copy of this repository, so the framework's files and
/// the application's sit side by side. Ownership is recorded per file, and the
/// hash is what lets an update tell a framework file nobody touched (safe to
/// replace) from one somebody patched. A file in no manifest is the
/// application's and is never read or written.
///
/// This is a persisted format: a release must read what the previous one wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub version: Version,
    /// The release's workspace `Cargo.toml`, the base of the next merge.
    pub cargo: Option<String>,
    pub files: BTreeMap<String, Entry>,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    version: String,
    #[serde(default)]
    cargo: Option<String>,
    files: BTreeMap<String, Entry>,
}

impl Manifest {
    pub const FILE: &'static str = "framework.json";

    /// Folders whose files are the application's once installed.
    pub const SEED_DIRECTORIES: &'static [&'static str] = &["app/", "modules/", "templates/", "lang/", "config/"];

    /// Single files that are the application's once installed.
    pub const SEED_FILES: &'static [&'static str] = &["README.md"];

    pub const MERGED_FILES: &'static [&'static str] = &["Cargo.toml"];

    /// Where an update never writes, whatever a manifest says: build output,
    /// runtime state, uploads and version control.
    pub const NEVER: &'static [&'static str] = &[".git/", "target/", "system/", "storage/"];

    /// Files an update never writes: secrets, the lockfile Cargo keeps for the
    /// application, and machine-local Cargo settings.
    pub const NEVER_FILES: &'static [&'static str] = &[".env", ".env.local", "Cargo.lock", ".cargo/config.toml"];

    /// The manifest of a release, from its unpacked tree as `git archive` made it.
    pub fn build(root: &Path, version: Version) -> UpdateResult<Self> {
        let mut files = BTreeMap::new();
        walk(root, root, &mut |path, full| {
            if path == Self::FILE || Self::untouchable(&path) {
                return Ok(());
            }
            Self::assert_safe(&path)?;
            let sha256 = hash_file(full).map_err(|e| UpdateError::new(format!("{path} cannot be read: {e}")))?;
            let role = Self::role_of(&path);
            files.insert(path, Entry { sha256, role });
            Ok(())
        })?;
        let cargo = match fs::read_to_string(root.join("Cargo.toml")) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(UpdateError::new(format!("Cargo.toml cannot be read: {e}"))),
        };
        Ok(Self { version, cargo, files })
    }

    pub fn read(path: &Path) -> UpdateResult<Self> {
        let json = fs::read_to_string(path)
            .map_err(|_| UpdateError::unreadable_manifest(&path.display().to_string(), "it cannot be read"))?;
        Self::from_json(&json, &path.display().to_string())
    }

    /// `source` names where it came from, for the error.
    pub fn from_json(json: &str, source: &str) -> UpdateResult<Self> {
        let stored: Stored = serde_json::from_str(json).map_err(|_| {
            UpdateError::unreadable_manifest(
                source,
                "it needs \"version\" and \"files\", each file a sha256 and a role",
            )
        })?;
        let version = Version::parse(&stored.version)
            .ok_or_else(|| UpdateError::unreadable_manifest(source, "its \"version\" is not like 1.2.3"))?;
        for (path, entry) in &stored.files {
            if entry.sha256.len() != 64 || !entry.sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return Err(UpdateError::unreadable_manifest(
                    source,
                    &format!("the entry for \"{path}\" is malformed"),
                ));
            }
            Self::assert_safe(path)?;
        }
        Ok(Self {
            version,
            cargo: stored.cargo,
            files: stored.files,
        })
    }

    pub fn to_json(&self) -> String {
        let stored = Stored {
            version: self.version.to_string(),
            cargo: self.cargo.clone(),
            files: self.files.clone(),
        };
        let mut json = serde_json::to_string_pretty(&stored).expect("a manifest is always JSON");
        json.push('\n');
        json
    }

    pub fn hash(&self, path: &str) -> Option<&str> {
        self.files.get(path).map(|e| e.sha256.as_str())
    }

    pub fn role(&self, path: &str) -> Option<Role> {
        self.files.get(path).map(|e| e.role)
    }

    /// Whose a path is when a release ships it.
    pub fn role_of(path: &str) -> Role {
        if Self::MERGED_FILES.contains(&path) {
            Role::Merged
        } else if Self::SEED_FILES.contains(&path) || Self::SEED_DIRECTORIES.iter().any(|d| path.starts_with(d)) {
            Role::Seed
        } else {
            Role::Owned
        }
    }

    /// A relative path inside the application, outside the places an update
    /// never writes.
    pub fn assert_safe(path: &str) -> UpdateResult<()> {
        let bytes = path.as_bytes();
        let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        let bad_segment = path
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == ".." || s.ends_with('.') || s.ends_with(' '));
        if path.is_empty()
            || path.starts_with('/')
            || drive
            || path.contains(['\\', '\0', ':'])
            || path.chars().any(char::is_control)
            || bad_segment
            || Self::untouchable(path)
        {
            return Err(UpdateError::unsafe_path(path));
        }
        Ok(())
    }

    /// Whether `path` is somewhere no update writes. Compared without case,
    /// since `System/` is `system/` on Windows and macOS.
    pub fn untouchable(path: &str) -> bool {
        let path = path.to_ascii_lowercase();
        Self::NEVER_FILES.iter().any(|never| path == never.to_ascii_lowercase())
            || Self::NEVER
                .iter()
                .any(|never| path == never.trim_end_matches('/') || path.starts_with(never))
    }
}

/// The SHA-256 of a file, as lowercase hex.
pub fn hash_file(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Every regular file under `dir`, as a path relative to `root` with `/`
/// between segments. Links are not followed.
fn walk(root: &Path, dir: &Path, found: &mut impl FnMut(String, &Path) -> UpdateResult<()>) -> UpdateResult<()> {
    let unreadable = |e: std::io::Error| UpdateError::new(format!("{} cannot be read: {e}", dir.display()));
    let mut entries = fs::read_dir(dir)
        .map_err(unreadable)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(unreadable)?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let full = entry.path();
        let kind = entry.file_type().map_err(unreadable)?;
        let relative = full
            .strip_prefix(root)
            .map_err(|_| UpdateError::new(format!("{} is outside the release", full.display())))?
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        if kind.is_dir() {
            if !Manifest::untouchable(&format!("{relative}/")) {
                walk(root, &full, found)?;
            }
        } else if kind.is_file() {
            found(relative, &full)?;
        }
    }
    Ok(())
}
