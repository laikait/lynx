//! Called from a module's `build.rs`. Finds the module's migrations, seeders,
//! templates, translations and assets and embeds them, so that adding the file is enough.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

pub fn module() {
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let out = PathBuf::from(env::var("OUT_DIR").expect("set by cargo"));
    let mut modules = String::new();

    let mut migrations = String::new();
    for (index, (name, path)) in files(&root.join("Database/Migrations"), "rs").iter().enumerate() {
        assert!(
            is_migration_name(name),
            "migration \"{name}\" is not named YYYY_MM_DD_HHMMSS_what_it_does"
        );
        writeln!(modules, "#[path = {:?}]\nmod migration_{index};", slashed(path)).unwrap();
        writeln!(migrations, "        ({name:?}, migration_{index}::migration()),").unwrap();
    }

    let mut seeders = String::new();
    for (index, (name, path)) in files(&root.join("Database/Seeders"), "rs").iter().enumerate() {
        writeln!(modules, "#[path = {:?}]\nmod seeder_{index};", slashed(path)).unwrap();
        // A seeder is written as an `async fn`; this gives it the type of one.
        writeln!(
            modules,
            "fn seed_{index}(db: &mut ::lynx::Transaction) -> ::lynx::BoxFuture<'_, ::lynx::Result<()>> {{\n    \
             Box::pin(seeder_{index}::run(db))\n}}"
        )
        .unwrap();
        writeln!(seeders, "        ({name:?}, seed_{index}),").unwrap();
    }

    let mut templates = String::new();
    let pages = files(&root.join("Templates"), "html").into_iter();
    // Plain text, such as a mail's, keeps its extension in its name.
    let texts = files(&root.join("Templates"), "txt")
        .into_iter()
        .map(|(name, path)| (format!("{name}.txt"), path));
    for (name, path) in pages.chain(texts) {
        writeln!(templates, "        ({name:?}, include_str!({:?})),", slashed(&path)).unwrap();
    }

    let mut translations = String::new();
    for (name, path) in files(&root.join("Lang"), "toml") {
        writeln!(translations, "        ({name:?}, include_str!({:?})),", slashed(&path)).unwrap();
    }

    let mut assets = String::new();
    for (name, path) in published(&root.join("assets")) {
        writeln!(
            assets,
            "        ({name:?}, include_bytes!({:?}).as_slice()),",
            slashed(&path)
        )
        .unwrap();
    }

    let code = format!(
        "{modules}\npub fn embedded() -> ::lynx::Embedded {{\n    ::lynx::Embedded {{\n        \
         migrations: vec![\n{migrations}        ],\n        seeders: vec![\n{seeders}        ],\n        \
         templates: vec![\n{templates}        ],\n        \
         translations: vec![\n{translations}        ],\n        \
         assets: vec![\n{assets}        ],\n    }}\n}}\n"
    );
    fs::write(out.join("embedded.rs"), code).expect("write embedded.rs");

    println!("cargo::rerun-if-changed=build.rs");
    // A missing directory is watched through its parent, so creating it is noticed.
    for directory in ["Database", "Templates", "Lang", "assets"] {
        if !root.join(directory).exists() {
            println!("cargo::rerun-if-changed={}", root.display());
        }
    }
    for directory in ["Database", "Templates", "Lang", "assets"] {
        watch(&root.join(directory));
    }
}

// Watching each path by name is what makes a deletion rerun the script: a path
// that has gone counts as changed.
fn watch(path: &Path) {
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    println!("cargo::rerun-if-changed={}", path.display());
    for entry in entries {
        let path = entry.expect("readable directory").path();
        if path.is_dir() {
            watch(&path);
        } else {
            println!("cargo::rerun-if-changed={}", path.display());
        }
    }
}

/// `(name relative to the directory, without extension; path)`, in name order.
fn files(directory: &Path, extension: &str) -> Vec<(String, PathBuf)> {
    fn walk(base: &Path, directory: &Path, extension: &str, found: &mut Vec<(String, PathBuf)>) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        for entry in entries {
            let path = entry.expect("readable directory").path();
            if path.is_dir() {
                walk(base, &path, extension, found);
            } else if path.extension().and_then(|e| e.to_str()) == Some(extension) {
                let relative = path.strip_prefix(base).expect("under base").with_extension("");
                found.push((slashed(&relative), path));
            }
        }
    }
    let mut found = Vec::new();
    walk(directory, directory, extension, &mut found);
    found.sort();
    found
}

/// Every file under `directory` as `(name with its extension; path)`, leaving out
/// files and folders whose name starts with a dot: none of those is ever served.
fn published(directory: &Path) -> Vec<(String, PathBuf)> {
    fn walk(base: &Path, directory: &Path, found: &mut Vec<(String, PathBuf)>) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        for entry in entries {
            let path = entry.expect("readable directory").path();
            if path.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')) {
                continue;
            }
            if path.is_dir() {
                walk(base, &path, found);
            } else {
                found.push((slashed(path.strip_prefix(base).expect("under base")), path));
            }
        }
    }
    let mut found = Vec::new();
    walk(directory, directory, &mut found);
    found.sort();
    found
}

fn slashed(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn is_migration_name(name: &str) -> bool {
    let parts: Vec<&str> = name.splitn(5, '_').collect();
    let digits = |part: &str, length: usize| part.len() == length && part.bytes().all(|b| b.is_ascii_digit());
    parts.len() == 5
        && digits(parts[0], 4)
        && digits(parts[1], 2)
        && digits(parts[2], 2)
        && digits(parts[3], 6)
        && !parts[4].is_empty()
        && parts[4]
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}
