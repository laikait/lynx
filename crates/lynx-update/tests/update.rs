//! Framework updates: manifests, plans, applying, rolling back, merging
//! Cargo.toml, and the two places releases come from.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use lynx_client::{Client, Fake, Reply};
use lynx_update::{
    ArchiveSource, Conflict, GithubSource, Manifest, Release, Role, Source, Updater, Version, check_target, hash_file,
    merge_cargo, unpack, upgrade_notes,
};
use sha2::{Digest, Sha256};

// ---------------------------------------------------------------- helpers

/// A folder under the temporary folder, removed when dropped.
struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Self {
        let mut random = [0u8; 6];
        getrandom::fill(&mut random).unwrap();
        let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let path = std::env::temp_dir().join(format!("lynx-update-{name}-{suffix}"));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn v(text: &str) -> Version {
    Version::parse(text).unwrap()
}

fn write(root: &Path, path: &str, contents: &str) {
    let full = root.join(path);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(full, contents).unwrap();
}

fn read(root: &Path, path: &str) -> Option<String> {
    fs::read_to_string(root.join(path)).ok()
}

/// A release folder holding `files` and its framework.json.
fn release(dir: &Path, version: &str, files: &[(&str, &str)]) -> Release {
    for (path, contents) in files {
        write(dir, path, contents);
    }
    let manifest = Manifest::build(dir, v(version)).unwrap();
    fs::write(dir.join(Manifest::FILE), manifest.to_json()).unwrap();
    Release::open(dir).unwrap()
}

/// An application installed from `release`: a copy of its files.
fn install(app: &Path, release: &Release) {
    for path in release.manifest.files.keys() {
        write(app, path, &read(&release.root, path).unwrap());
    }
    fs::write(app.join(Manifest::FILE), release.manifest.to_json()).unwrap();
}

/// Every file under `root` but the backups, with its contents.
fn snapshot(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            if relative.starts_with("system/Backups") {
                continue;
            }
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                out.insert(relative, fs::read_to_string(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// A tar header for `name`, of `kind`, holding `size` bytes.
fn header(name: &str, size: usize, kind: u8) -> [u8; 512] {
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    h[100..108].copy_from_slice(b"0000644\0");
    h[108..116].copy_from_slice(b"0000000\0");
    h[116..124].copy_from_slice(b"0000000\0");
    h[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    h[136..148].copy_from_slice(b"00000000000\0");
    h[156] = kind;
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[148..156].copy_from_slice(b"        ");
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    h
}

/// A gzipped tar of `entries`: (name, contents, kind). A name longer than a
/// ustar header holds goes in a pax header first, as git archive does.
fn tar_gz(entries: &[(&str, &[u8], u8)]) -> Vec<u8> {
    let mut tar = Vec::new();
    let entry = |tar: &mut Vec<u8>, name: &str, data: &[u8], kind: u8| {
        tar.extend_from_slice(&header(name, data.len(), kind));
        tar.extend_from_slice(data);
        tar.resize(tar.len().div_ceil(512) * 512, 0);
    };
    // The global header git archive begins with.
    entry(
        &mut tar,
        "pax_global_header",
        b"52 comment=0123456789abcdef0123456789abcdef01234567\n",
        b'g',
    );
    for (name, data, kind) in entries {
        if name.len() > 99 {
            let record = format!(" path={name}\n");
            let mut length = record.len() + 1;
            while format!("{length}{record}").len() != length {
                length += 1;
            }
            entry(&mut tar, "PaxHeader", format!("{length}{record}").as_bytes(), b'x');
            entry(&mut tar, "placeholder", data, *kind);
        } else {
            entry(&mut tar, name, data, *kind);
        }
    }
    tar.extend_from_slice(&[0u8; 1024]);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar).unwrap();
    gz.finish().unwrap()
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// A release archive of `release`'s folder, under `lynx/`.
fn archive_of(release: &Release) -> Vec<u8> {
    let mut entries: Vec<(String, Vec<u8>)> = release
        .manifest
        .files
        .keys()
        .map(|p| (format!("lynx/{p}"), fs::read(release.path(p)).unwrap()))
        .collect();
    entries.push((
        format!("lynx/{}", Manifest::FILE),
        fs::read(release.path(Manifest::FILE)).unwrap(),
    ));
    let borrowed: Vec<(&str, &[u8], u8)> = entries.iter().map(|(n, d)| (n.as_str(), d.as_slice(), b'0')).collect();
    tar_gz(&borrowed)
}

// ---------------------------------------------------------------- versions

#[test]
fn versions_parse_and_order() {
    assert_eq!(
        v("v1.2.3"),
        Version {
            major: 1,
            minor: 2,
            patch: 3
        }
    );
    assert!(v("1.10.0") > v("1.9.9"));
    for bad in ["1.2", "1.2.3.4", "1.2.x", "", "v", "1..3", "1.2.3-beta"] {
        assert!(Version::parse(bad).is_none(), "{bad}");
    }
    assert_eq!(v("0.1.0").to_string(), "0.1.0");
}

#[test]
fn going_back_or_across_a_major_version_needs_asking() {
    assert!(check_target(v("1.2.0"), v("1.3.0"), false, false).is_ok());
    let back = check_target(v("1.2.0"), v("1.1.0"), false, false).unwrap_err();
    assert!(back.message().contains("--force"), "{back}");
    assert!(check_target(v("1.2.0"), v("1.1.0"), true, false).is_ok());
    let major = check_target(v("1.2.0"), v("2.0.0"), false, false).unwrap_err();
    assert!(major.message().contains("--major"), "{major}");
    assert!(check_target(v("1.2.0"), v("2.0.0"), false, true).is_ok());
}

// ---------------------------------------------------------------- manifests

#[test]
fn files_have_owners_and_some_places_are_never_written() {
    assert_eq!(Manifest::role_of("crates/lynx-http/src/lib.rs"), Role::Owned);
    assert_eq!(Manifest::role_of("docs/architecture.md"), Role::Owned);
    for seed in [
        "app/src/lib.rs",
        "modules/Notes/src/lib.rs",
        "config/app.toml",
        "templates/a.html",
        "lang/en.toml",
        "README.md",
    ] {
        assert_eq!(Manifest::role_of(seed), Role::Seed, "{seed}");
    }
    assert_eq!(Manifest::role_of("Cargo.toml"), Role::Merged);
    assert_eq!(Manifest::role_of("crates/lynx/Cargo.toml"), Role::Owned);

    for never in [
        "system/app.db",
        "System/app.db",
        "storage/x",
        "target/debug/x",
        ".git/config",
        "Cargo.lock",
        ".env",
        ".cargo/config.toml",
    ] {
        assert!(Manifest::untouchable(never), "{never}");
        assert!(Manifest::assert_safe(never).is_err(), "{never}");
    }
    for bad in [
        "../x",
        "/etc/passwd",
        "C:/x",
        "a\\b",
        "a/./b",
        "a//b",
        "a/../b",
        "",
        "a/b.",
        "x:y",
    ] {
        assert!(Manifest::assert_safe(bad).is_err(), "{bad}");
    }
    assert!(Manifest::assert_safe("crates/lynx/src/lib.rs").is_ok());
}

#[test]
fn a_manifest_lists_the_release_and_reads_back() {
    let dir = Temp::new("manifest");
    let root = dir.path();
    write(root, "crates/lynx/src/lib.rs", "pub fn a() {}\n");
    write(root, "config/app.toml", "name = 'x'\n");
    write(root, "Cargo.toml", "[workspace]\nmembers = ['crates/*']\n");
    write(root, "system/app.db", "runtime");
    write(root, "target/debug/x", "build");
    write(root, "Cargo.lock", "lock");
    write(root, Manifest::FILE, "old");

    let manifest = Manifest::build(root, v("0.2.0")).unwrap();
    let paths: Vec<&str> = manifest.files.keys().map(String::as_str).collect();
    assert_eq!(paths, ["Cargo.toml", "config/app.toml", "crates/lynx/src/lib.rs"]);
    assert_eq!(
        manifest.hash("crates/lynx/src/lib.rs"),
        Some(sha256(b"pub fn a() {}\n").as_str())
    );
    assert_eq!(manifest.role("config/app.toml"), Some(Role::Seed));
    assert_eq!(manifest.cargo.as_deref(), Some("[workspace]\nmembers = ['crates/*']\n"));

    let back = Manifest::from_json(&manifest.to_json(), "test").unwrap();
    assert_eq!(back, manifest);
}

#[test]
fn a_malformed_manifest_is_refused() {
    let entry = |path: &str, sha: &str| {
        format!(r#"{{"version": "1.0.0", "files": {{"{path}": {{"sha256": "{sha}", "role": "owned"}}}}}}"#)
    };
    let good = "a".repeat(64);
    assert!(Manifest::from_json(&entry("crates/x.rs", &good), "t").is_ok());
    assert!(Manifest::from_json(&entry("crates/x.rs", "abc"), "t").is_err());
    assert!(Manifest::from_json(&entry("crates/x.rs", &"A".repeat(64)), "t").is_err());
    let unsafe_path = Manifest::from_json(&entry("../outside.rs", &good), "t").unwrap_err();
    assert!(unsafe_path.message().contains("../outside.rs"), "{unsafe_path}");
    assert!(Manifest::from_json(&entry("system/app.db", &good), "t").is_err());
    assert!(Manifest::from_json(r#"{"version": "one", "files": {}}"#, "t").is_err());
    assert!(
        Manifest::from_json(
            r#"{"version": "1.0.0", "files": {"a": {"sha256": "x", "role": "mine"}}}"#,
            "t"
        )
        .is_err()
    );
    assert!(Manifest::from_json("[]", "t").is_err());
}

// ---------------------------------------------------------------- plans

#[test]
fn a_plan_decides_each_file_from_three_hashes() {
    let (old_dir, new_dir, app) = (Temp::new("old"), Temp::new("new"), Temp::new("app"));
    let old = release(
        old_dir.path(),
        "1.0.0",
        &[
            ("crates/same.rs", "same"),
            ("crates/update.rs", "one"),
            ("crates/edited.rs", "one"),
            ("crates/deleted_here.rs", "one"),
            ("crates/dropped.rs", "one"),
            ("crates/dropped_edited.rs", "one"),
            ("config/kept.toml", "one"),
            ("config/changed.toml", "one"),
            ("config/edited_same.toml", "one"),
        ],
    );
    install(app.path(), &old);
    write(app.path(), "crates/edited.rs", "mine");
    fs::remove_file(app.path().join("crates/deleted_here.rs")).unwrap();
    write(app.path(), "crates/dropped_edited.rs", "mine");
    write(app.path(), "crates/in_the_way.rs", "mine");
    write(app.path(), "crates/already.rs", "two");
    write(app.path(), "config/changed.toml", "mine");
    write(app.path(), "config/edited_same.toml", "mine");
    write(app.path(), "app/src/mine.rs", "never looked at");

    let new = release(
        new_dir.path(),
        "1.1.0",
        &[
            ("crates/same.rs", "same"),
            ("crates/update.rs", "two"),
            ("crates/edited.rs", "two"),
            ("crates/deleted_here.rs", "two"),
            ("crates/added.rs", "two"),
            ("crates/in_the_way.rs", "two"),
            ("crates/already.rs", "two"),
            ("config/kept.toml", "one"),
            ("config/changed.toml", "two"),
            ("config/edited_same.toml", "one"),
            ("config/new.toml", "two"),
        ],
    );
    let plan = Updater::new(app.path()).plan(&old.manifest, &new).unwrap();

    assert_eq!((plan.from, plan.to), (v("1.0.0"), v("1.1.0")));
    assert_eq!(plan.update, ["crates/update.rs"]);
    assert_eq!(plan.add, ["crates/added.rs"]);
    assert_eq!(plan.delete, ["crates/dropped.rs"]);
    assert_eq!(
        plan.conflicts,
        BTreeMap::from([
            ("crates/deleted_here.rs".to_owned(), Conflict::DeletedHere),
            ("crates/dropped_edited.rs".to_owned(), Conflict::RemovedButEdited),
            ("crates/edited.rs".to_owned(), Conflict::Edited),
            ("crates/in_the_way.rs".to_owned(), Conflict::InTheWay),
        ])
    );
    assert_eq!(plan.seed_add, ["config/new.toml"]);
    assert_eq!(plan.seed_changed, ["config/changed.toml"]);
    assert!(plan.has_conflicts() && !plan.is_empty());
}

// ---------------------------------------------------------------- applying

#[test]
fn an_update_writes_the_plan_backs_up_and_rolls_back_exactly() {
    let (old_dir, new_dir, app) = (Temp::new("old"), Temp::new("new"), Temp::new("app"));
    let old = release(
        old_dir.path(),
        "1.0.0",
        &[
            ("crates/a.rs", "one"),
            ("crates/gone/b.rs", "one"),
            ("config/app.toml", "one"),
        ],
    );
    install(app.path(), &old);
    write(app.path(), "config/app.toml", "mine");
    write(app.path(), "app/src/main.rs", "mine");
    let before = snapshot(app.path());

    let new = release(
        new_dir.path(),
        "1.1.0",
        &[
            ("crates/a.rs", "two"),
            ("crates/new/c.rs", "two"),
            ("config/app.toml", "two"),
            ("config/extra.toml", "two"),
        ],
    );
    let updater = Updater::new(app.path());
    let installed = updater.installed().unwrap().unwrap();
    let plan = updater.plan(&installed, &new).unwrap();
    let backup = updater.apply(&plan, &new, false).unwrap();
    assert!(
        backup.starts_with("system/Backups/framework-1.0.0-to-1.1.0-"),
        "{backup}"
    );

    let root = app.path();
    assert_eq!(read(root, "crates/a.rs").as_deref(), Some("two"));
    assert_eq!(read(root, "crates/new/c.rs").as_deref(), Some("two"));
    assert_eq!(read(root, "crates/gone/b.rs"), None);
    assert!(!root.join("crates/gone").exists(), "an emptied folder goes too");
    assert_eq!(read(root, "config/app.toml").as_deref(), Some("mine"));
    assert_eq!(read(root, "config/app.toml.dist").as_deref(), Some("two"));
    assert_eq!(read(root, "config/extra.toml").as_deref(), Some("two"));
    assert_eq!(read(root, "app/src/main.rs").as_deref(), Some("mine"));
    assert_eq!(updater.installed().unwrap().unwrap().version, v("1.1.0"));
    assert_eq!(
        read(root, &format!("{backup}/files/crates/a.rs")).as_deref(),
        Some("one")
    );
    assert_eq!(updater.latest_backup().unwrap().as_deref(), Some(backup.as_str()));

    let rolled = updater.rollback(None).unwrap();
    assert_eq!((rolled.from.as_str(), rolled.to.as_str()), ("1.1.0", "1.0.0"));
    assert_eq!(rolled.backup, backup);
    assert_eq!(snapshot(root), before);
    assert_eq!(updater.latest_backup().unwrap(), None);
    assert!(
        updater
            .rollback(None)
            .unwrap_err()
            .message()
            .contains("no framework update")
    );
}

#[test]
fn an_edited_framework_file_stops_the_update_unless_forced() {
    let (old_dir, new_dir, app) = (Temp::new("old"), Temp::new("new"), Temp::new("app"));
    let old = release(
        old_dir.path(),
        "1.0.0",
        &[("crates/a.rs", "one"), ("crates/b.rs", "one")],
    );
    install(app.path(), &old);
    write(app.path(), "crates/a.rs", "patched here");
    let new = release(
        new_dir.path(),
        "1.1.0",
        &[("crates/a.rs", "two"), ("crates/b.rs", "two")],
    );
    let updater = Updater::new(app.path());
    let plan = updater.plan(&old.manifest, &new).unwrap();

    let refused = updater.apply(&plan, &new, false).unwrap_err();
    assert!(refused.message().contains("crates/a.rs"), "{refused}");
    assert_eq!(
        read(app.path(), "crates/b.rs").as_deref(),
        Some("one"),
        "nothing was written"
    );

    let backup = updater.apply(&plan, &new, true).unwrap();
    assert_eq!(read(app.path(), "crates/a.rs").as_deref(), Some("two"));
    assert_eq!(
        read(app.path(), &format!("{backup}/files/crates/a.rs")).as_deref(),
        Some("patched here"),
        "the edited copy is in the backup"
    );
}

#[test]
fn a_release_file_that_differs_from_its_manifest_is_refused() {
    let (old_dir, new_dir, app) = (Temp::new("old"), Temp::new("new"), Temp::new("app"));
    let old = release(old_dir.path(), "1.0.0", &[("crates/a.rs", "one")]);
    install(app.path(), &old);
    let new = release(new_dir.path(), "1.1.0", &[("crates/a.rs", "two")]);
    write(new_dir.path(), "crates/a.rs", "tampered");
    let updater = Updater::new(app.path());
    let plan = updater.plan(&old.manifest, &new).unwrap();
    let refused = updater.apply(&plan, &new, false).unwrap_err();
    assert!(refused.message().contains("differs from its manifest"), "{refused}");
    assert_eq!(read(app.path(), "crates/a.rs").as_deref(), Some("one"));
}

#[test]
fn a_plan_made_for_another_installed_version_is_refused() {
    let (old_dir, new_dir, app) = (Temp::new("old"), Temp::new("new"), Temp::new("app"));
    let old = release(old_dir.path(), "1.0.0", &[("crates/a.rs", "one")]);
    install(app.path(), &old);
    let new = release(new_dir.path(), "1.1.0", &[("crates/a.rs", "two")]);
    let updater = Updater::new(app.path());
    let plan = updater.plan(&old.manifest, &new).unwrap();
    let mut moved = old.manifest.clone();
    moved.version = v("1.0.5");
    fs::write(app.path().join(Manifest::FILE), moved.to_json()).unwrap();
    let refused = updater.apply(&plan, &new, false).unwrap_err();
    assert!(refused.message().contains("1.0.5"), "{refused}");
}

#[test]
fn a_failed_write_puts_back_what_was_already_written() {
    let (old_dir, new_dir, app) = (Temp::new("old"), Temp::new("new"), Temp::new("app"));
    let old = release(old_dir.path(), "1.0.0", &[("crates/a.rs", "one")]);
    install(app.path(), &old);
    // A folder, not empty, where the release adds a file: it cannot be written.
    write(app.path(), "crates/z.rs/inside", "in the way");
    let new = release(
        new_dir.path(),
        "1.1.0",
        &[("crates/a.rs", "two"), ("crates/z.rs", "two")],
    );
    let updater = Updater::new(app.path());
    let plan = updater.plan(&old.manifest, &new).unwrap();
    assert_eq!(plan.add, ["crates/z.rs"]);

    let failed = updater.apply(&plan, &new, false).unwrap_err();
    assert!(failed.message().contains("rolled back"), "{failed}");
    assert_eq!(read(app.path(), "crates/a.rs").as_deref(), Some("one"));
    assert_eq!(updater.installed().unwrap().unwrap().version, v("1.0.0"));
    assert_eq!(
        updater.latest_backup().unwrap(),
        None,
        "the backup is marked as rolled back"
    );
}

#[test]
fn rolling_back_twice_undoes_the_update_before() {
    let dirs = [Temp::new("r1"), Temp::new("r2"), Temp::new("r3")];
    let app = Temp::new("app");
    let r1 = release(dirs[0].path(), "1.0.0", &[("crates/a.rs", "one")]);
    let r2 = release(dirs[1].path(), "1.1.0", &[("crates/a.rs", "two")]);
    let r3 = release(dirs[2].path(), "1.2.0", &[("crates/a.rs", "three")]);
    install(app.path(), &r1);
    let updater = Updater::new(app.path());
    let first = updater
        .apply(&updater.plan(&r1.manifest, &r2).unwrap(), &r2, false)
        .unwrap();
    let second = updater
        .apply(&updater.plan(&r2.manifest, &r3).unwrap(), &r3, false)
        .unwrap();
    assert_eq!(read(app.path(), "crates/a.rs").as_deref(), Some("three"));

    let refused = updater.rollback(Some(&first)).unwrap_err();
    assert!(refused.message().contains("not the latest"), "{refused}");
    assert_eq!(updater.rollback(Some(&second)).unwrap().to, "1.1.0");
    assert_eq!(read(app.path(), "crates/a.rs").as_deref(), Some("two"));
    assert_eq!(updater.rollback(None).unwrap().to, "1.0.0");
    assert_eq!(read(app.path(), "crates/a.rs").as_deref(), Some("one"));
}

// ---------------------------------------------------------------- Cargo.toml

const OLD_CARGO: &str = r#"[workspace]
members = ["crates/*", "modules/*", "app"]

[workspace.package]
version = "1.0.0"
rust-version = "1.90"

[workspace.dependencies]
serde = "1"
tokio = "1.40"
old-thing = "0.1"

[profile.release]
lto = "thin"
"#;

const NEW_CARGO: &str = r#"[workspace]
members = ["crates/*", "modules/*", "app"]

[workspace.package]
version = "1.1.0"
rust-version = "1.94"

[workspace.dependencies]
serde = "1"
tokio = "1.48"
regex = "1"

[profile.release]
lto = "fat"
"#;

#[test]
fn cargo_toml_is_merged_key_by_key_keeping_the_application_s_layout() {
    let local = r#"[workspace]
members = ["crates/*", "modules/*", "app"]

[workspace.package]
version = "1.0.0"
# Raised for our own code.
rust-version = "1.92"

[workspace.dependencies]
serde = "1"
tokio = "1.40"
old-thing = "0.1"
# Ours.
reqwest = "0.12"

[profile.release]
lto = "off"
"#;
    let merge = merge_cargo(local, OLD_CARGO, NEW_CARGO).unwrap();
    let merged = merge.merged.expect("it changes");
    let table: toml::Table = merged.parse().unwrap();
    let get = |path: &str| {
        let mut value = toml::Value::Table(table.clone());
        for key in path.split('.') {
            value = value.get(key)?.clone();
        }
        Some(value)
    };
    let text = |path: &str| get(path).and_then(|v| v.as_str().map(str::to_owned));
    assert_eq!(
        text("workspace.package.version").as_deref(),
        Some("1.1.0"),
        "untouched here: taken"
    );
    assert_eq!(
        text("workspace.dependencies.tokio").as_deref(),
        Some("1.48"),
        "a bump arrives"
    );
    assert_eq!(
        text("workspace.dependencies.regex").as_deref(),
        Some("1"),
        "a new one arrives"
    );
    assert_eq!(get("workspace.dependencies.old-thing"), None, "a dropped one goes");
    assert_eq!(
        text("workspace.dependencies.reqwest").as_deref(),
        Some("0.12"),
        "ours stays"
    );
    assert_eq!(
        text("workspace.package.rust-version").as_deref(),
        Some("1.94"),
        "both changed: the release wins"
    );
    assert_eq!(
        text("profile.release.lto").as_deref(),
        Some("off"),
        "both changed elsewhere: ours stays"
    );
    assert!(
        merged.contains("# Ours.") && merged.contains("# Raised for our own code."),
        "{merged}"
    );
    assert_eq!(merge.notes.len(), 2, "{:?}", merge.notes);
    assert!(
        merge
            .notes
            .iter()
            .any(|n| n.starts_with("workspace.package.rust-version: the release's"))
    );
    assert!(
        merge
            .notes
            .iter()
            .any(|n| n.starts_with("profile.release.lto: kept this application's"))
    );

    let unchanged = merge_cargo(OLD_CARGO, OLD_CARGO, OLD_CARGO).unwrap();
    assert_eq!(
        unchanged,
        lynx_update::CargoMerge {
            merged: None,
            notes: vec![]
        }
    );
    assert!(merge_cargo("not = [toml", OLD_CARGO, NEW_CARGO).is_err());
}

#[test]
fn an_update_merges_cargo_toml_and_a_rollback_restores_it() {
    let (old_dir, new_dir, app) = (Temp::new("old"), Temp::new("new"), Temp::new("app"));
    let old = release(
        old_dir.path(),
        "1.0.0",
        &[("Cargo.toml", OLD_CARGO), ("crates/a.rs", "one")],
    );
    install(app.path(), &old);
    let local = OLD_CARGO.replace("old-thing = \"0.1\"\n", "old-thing = \"0.1\"\nmine = \"2\"\n");
    write(app.path(), "Cargo.toml", &local);
    let new = release(
        new_dir.path(),
        "1.1.0",
        &[("Cargo.toml", NEW_CARGO), ("crates/a.rs", "one")],
    );
    let updater = Updater::new(app.path());
    let plan = updater.plan(&old.manifest, &new).unwrap();
    assert!(
        plan.update.is_empty() && plan.conflicts.is_empty(),
        "Cargo.toml is merged, not replaced"
    );
    assert!(plan.cargo.is_some());

    updater.apply(&plan, &new, false).unwrap();
    let merged = read(app.path(), "Cargo.toml").unwrap();
    assert!(
        merged.contains("mine = \"2\"") && merged.contains("tokio = \"1.48\""),
        "{merged}"
    );
    assert_eq!(
        updater.installed().unwrap().unwrap().cargo.as_deref(),
        Some(NEW_CARGO),
        "the next merge starts from this release's"
    );
    updater.rollback(None).unwrap();
    assert_eq!(read(app.path(), "Cargo.toml").unwrap(), local);
}

// ---------------------------------------------------------------- archives

#[test]
fn an_archive_is_checked_unpacked_and_read_without_unpacking() {
    let (dir, work, store) = (Temp::new("rel"), Temp::new("work"), Temp::new("store"));
    let long = format!("crates/{}/lib.rs", "deep".repeat(30));
    let built = release(dir.path(), "1.1.0", &[("crates/a.rs", "two"), (&long, "long")]);
    let bytes = archive_of(&built);
    let archive = store.path().join("lynx-v1.1.0.tar.gz");
    fs::write(&archive, &bytes).unwrap();
    fs::write(
        store.path().join("lynx-v1.1.0.tar.gz.sha256"),
        format!("{}  lynx-v1.1.0.tar.gz\n", sha256(&bytes)),
    )
    .unwrap();

    let source = ArchiveSource::new(&archive);
    assert_eq!(source.latest().unwrap(), v("1.1.0"));
    assert_eq!(source.manifest(v("1.1.0")).unwrap(), built.manifest);
    assert!(source.manifest(v("1.0.0")).is_none());

    let fetched = source.fetch(v("1.1.0"), work.path()).unwrap();
    assert!(fetched.root.ends_with("lynx"), "{}", fetched.root.display());
    assert_eq!(read(&fetched.root, &long).as_deref(), Some("long"));
    assert_eq!(hash_file(&fetched.path("crates/a.rs")).unwrap(), sha256(b"two"));

    let wrong = source.fetch(v("1.2.0"), Temp::new("work2").path()).unwrap_err();
    assert!(wrong.message().contains("1.2.0"), "{wrong}");

    fs::write(
        store.path().join("lynx-v1.1.0.tar.gz.sha256"),
        format!("{}  x\n", "0".repeat(64)),
    )
    .unwrap();
    let mismatch = source.fetch(v("1.1.0"), Temp::new("work3").path()).unwrap_err();
    assert!(mismatch.message().contains("checksum"), "{mismatch}");

    // A folder is a release too.
    let folder = ArchiveSource::new(dir.path());
    assert_eq!(folder.fetch(v("1.1.0"), work.path()).unwrap().root, dir.path());
}

#[test]
fn an_archive_cannot_write_outside_its_folder_or_hold_links() {
    let store = Temp::new("store");
    let cases: [(&str, Vec<u8>); 4] = [
        ("traversal", tar_gz(&[("lynx/../../evil.rs", b"x", b'0')])),
        ("absolute", tar_gz(&[("/etc/evil", b"x", b'0')])),
        ("link", tar_gz(&[("lynx/link", b"", b'2')])),
        ("truncated", tar_gz(&[("lynx/a.rs", b"x", b'0')])[..20].to_vec()),
    ];
    for (name, bytes) in cases {
        let archive = store.path().join(format!("{name}.tar.gz"));
        fs::write(&archive, bytes).unwrap();
        let work = Temp::new("work");
        assert!(unpack(&archive, work.path()).is_err(), "{name}");
        assert!(!store.path().join("evil.rs").exists(), "{name}");
    }
    let none = store.path().join("none.tar.gz");
    fs::write(&none, tar_gz(&[("lynx/a.rs", b"x", b'0')])).unwrap();
    let refused = unpack(&none, Temp::new("work").path()).unwrap_err();
    assert!(refused.message().contains("no framework.json"), "{refused}");
}

// ---------------------------------------------------------------- GitHub

fn github_release(version: &str, assets: &[(&str, &str)]) -> serde_json::Value {
    serde_json::json!({
        "tag_name": format!("v{version}"),
        "assets": assets.iter().map(|(n, u)| serde_json::json!({"name": n, "browser_download_url": u})).collect::<Vec<_>>(),
    })
}

#[tokio::test]
async fn releases_come_from_github_checked_against_their_checksum() {
    let dir = Temp::new("rel");
    let built = release(dir.path(), "1.1.0", &[("crates/a.rs", "two")]);
    let bytes = archive_of(&built);
    let api = "https://api.github.com/repos/laikait/lynx/releases";
    let assets = [
        ("lynx-v1.1.0.tar.gz", "https://downloads.test/archive"),
        ("lynx-v1.1.0.tar.gz.sha256", "https://downloads.test/sum"),
        ("framework.json", "https://downloads.test/manifest"),
    ];
    let fake = Fake::new()
        .reply(
            &format!("{api}/latest"),
            Reply::new(200).json(&github_release("1.1.0", &assets)),
        )
        .reply(&format!("{api}/tags/v1.0.0"), Reply::new(404))
        .reply("https://downloads.test/archive", Reply::new(200).body(bytes.clone()))
        .reply(
            "https://downloads.test/sum",
            Reply::new(200).body(format!("{}  lynx-v1.1.0.tar.gz\n", sha256(&bytes))),
        )
        .reply(
            "https://downloads.test/manifest",
            Reply::new(200).body(built.manifest.to_json()),
        );
    let source = Source::Github(GithubSource::new(&Client::new().faked(&fake)));
    assert_eq!(source.describe(), "github.com/laikait/lynx");
    assert_eq!(source.latest().await.unwrap(), v("1.1.0"));
    assert_eq!(source.manifest(v("1.1.0")).await, Some(built.manifest.clone()));
    assert_eq!(source.manifest(v("1.0.0")).await, None);

    let work = Temp::new("work");
    let fetched = source.fetch(v("1.1.0"), work.path()).await.unwrap();
    assert_eq!(fetched.manifest, built.manifest);
    assert_eq!(read(&fetched.root, "crates/a.rs").as_deref(), Some("two"));
    let accept = fake.requests()[0].header("accept").unwrap_or_default().to_owned();
    assert!(accept.contains("application/vnd.github+json"), "{accept}");

    let tampered = Fake::new()
        .reply(
            &format!("{api}/latest"),
            Reply::new(200).json(&github_release("1.1.0", &assets)),
        )
        .reply("https://downloads.test/archive", Reply::new(200).body(bytes.clone()))
        .reply(
            "https://downloads.test/sum",
            Reply::new(200).body(format!("{}  x\n", "0".repeat(64))),
        );
    let source = GithubSource::new(&Client::new().faked(&tampered));
    source.latest().await.unwrap();
    let work = Temp::new("work");
    let refused = source.fetch(v("1.1.0"), work.path()).await.unwrap_err();
    assert!(refused.message().contains("checksum"), "{refused}");
    assert!(!work.path().join("release").exists(), "nothing was unpacked");

    let bare = Fake::new().reply(
        &format!("{api}/latest"),
        Reply::new(200).json(&github_release("1.1.0", &[])),
    );
    let source = GithubSource::new(&Client::new().faked(&bare));
    source.latest().await.unwrap();
    let missing = source.fetch(v("1.1.0"), Temp::new("work").path()).await.unwrap_err();
    assert!(missing.message().contains("has no lynx-v1.1.0.tar.gz"), "{missing}");

    let down = Fake::new().reply(&format!("{api}/latest"), Reply::new(503));
    let failed = GithubSource::new(&Client::new().faked(&down))
        .latest()
        .await
        .unwrap_err();
    assert!(failed.message().contains("HTTP 503"), "{failed}");
}

// ---------------------------------------------------------------- notes

#[test]
fn upgrade_notes_are_the_sections_between_two_versions() {
    let markdown = "# Upgrading\n\nIntro.\n\n## To 1.3.0, from 1.2\n\nThree.\n\n## To v1.2.0\n\nTwo.\n\n## To 1.1.0\n\nOne.\n\n## Older\n\nOld.\n";
    let notes = upgrade_notes(markdown, v("1.1.0"), v("1.3.0"));
    assert_eq!(notes, ["## To 1.3.0, from 1.2\n\nThree.\n", "## To v1.2.0\n\nTwo.\n"]);
    assert!(upgrade_notes(markdown, v("1.3.0"), v("1.4.0")).is_empty());
}
