use std::sync::atomic::{AtomicU32, Ordering};

use super::*;

static FOLDERS: AtomicU32 = AtomicU32::new(0);

// A folder of its own under the temporary one, removed when dropped.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "lynx-storage-{}-{}",
            std::process::id(),
            FOLDERS.fetch_add(1, Ordering::Relaxed)
        ));
        Self(path)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn local(folder: &Folder) -> Disk {
    Disk::new(Arc::new(LocalDriver::new(&folder.0).unwrap()))
}

fn config(toml: &[(&str, &str)]) -> Config {
    let mut config = Config::default();
    for (key, value) in toml {
        config.set(key, *value);
    }
    config
}

#[test]
fn only_plain_relative_paths_are_taken() {
    for good in ["a", "a/b.txt", "avatars/ab12.png", "é/ü.txt", "a b/c"] {
        assert!(clean(good, false).is_ok(), "{good}");
    }
    for bad in [
        "",
        "/a",
        "a/",
        "a//b",
        "../a",
        "a/../b",
        "a/./b",
        ".htaccess",
        "a/.hidden",
        "a\\b",
        "c:/a",
        "a:b",
        "a\0b",
        "a\nb",
        "con",
        "dir/NUL.txt",
        "lpt1.log",
        "a/b ",
        "a?b",
        "a*b",
    ] {
        assert!(clean(bad, false).is_err(), "{bad:?}");
    }
    assert!(clean(&"a".repeat(256), false).is_err());
    assert!(clean(&"a/".repeat(600), false).is_err());
    // Only a prefix may be empty.
    assert!(clean("", true).is_ok());
}

#[tokio::test]
async fn a_disk_keeps_reads_lists_copies_and_deletes() {
    let folder = Folder::new();
    for disk in [Disk::memory(), local(&folder)] {
        assert_eq!(disk.get("a/one.txt").await.unwrap(), None);
        assert!(!disk.exists("a/one.txt").await.unwrap());
        disk.put("a/one.txt", "first").await.unwrap();
        disk.put("a/b/two.txt", Bytes::from_static(b"second")).await.unwrap();
        disk.put("c.txt", "third").await.unwrap();
        assert_eq!(disk.get_text("a/one.txt").await.unwrap().as_deref(), Some("first"));
        assert_eq!(disk.size("a/b/two.txt").await.unwrap(), Some(6));

        // Written again, it is replaced.
        disk.put("a/one.txt", "changed").await.unwrap();
        assert_eq!(disk.get_text("a/one.txt").await.unwrap().as_deref(), Some("changed"));

        assert_eq!(disk.list("").await.unwrap(), ["a/b/two.txt", "a/one.txt", "c.txt"]);
        assert_eq!(disk.list("a").await.unwrap(), ["a/b/two.txt", "a/one.txt"]);
        // "a" is a folder, not a start of names: "ab" is not below it.
        disk.put("ab.txt", "x").await.unwrap();
        assert_eq!(disk.list("a").await.unwrap(), ["a/b/two.txt", "a/one.txt"]);
        assert!(disk.list("nothing").await.unwrap().is_empty());

        assert!(disk.copy("c.txt", "d/copy.txt").await.unwrap());
        assert_eq!(disk.get_text("d/copy.txt").await.unwrap().as_deref(), Some("third"));
        assert!(!disk.copy("missing.txt", "d/other.txt").await.unwrap());

        assert!(disk.delete("c.txt").await.unwrap());
        assert!(!disk.delete("c.txt").await.unwrap());
        assert!(!disk.exists("c.txt").await.unwrap());
        // A folder is not a file, and a file is not a folder.
        assert!(!disk.delete("a").await.unwrap());
        assert_eq!(disk.get("a").await.unwrap(), None);
        assert_eq!(disk.get("a/one.txt/inside").await.unwrap(), None);
    }
}

#[tokio::test]
async fn a_bad_path_never_reaches_the_driver() {
    let disk = Disk::memory();
    for bad in ["../x", "/x", "a//b", ""] {
        assert!(disk.put(bad, "x").await.is_err());
        assert!(disk.get(bad).await.is_err());
        assert!(disk.delete(bad).await.is_err());
        assert!(disk.url(bad).is_err());
    }
    assert!(disk.list("../x").await.is_err());
    assert!(disk.copy("a", "../b").await.is_err());
}

#[tokio::test]
async fn files_are_bounded_one_by_one_and_in_memory_all_together() {
    let disk = Disk::memory().with_max_bytes(4);
    disk.put("a", "1234").await.unwrap();
    assert!(disk.put("b", "12345").await.is_err());

    let small = Disk::new(Arc::new(MemoryDriver::new(10)));
    small.put("a", "123456").await.unwrap();
    assert!(small.put("b", "12345").await.is_err());
    // Writing a file again counts what it was.
    small.put("a", "1234567890").await.unwrap();
    small.delete("a").await.unwrap();
    small.put("b", "12345").await.unwrap();

    // A local disk will not read what is larger than it is allowed.
    let folder = Folder::new();
    let driver = LocalDriver::new(&folder.0).unwrap().with_max_bytes(3);
    let big = Disk::new(Arc::new(driver)).with_max_bytes(100);
    big.put("a", "12345").await.unwrap();
    assert!(big.get("a").await.is_err());
    assert_eq!(big.size("a").await.unwrap(), Some(5));
}

#[tokio::test]
async fn a_local_file_is_never_seen_half_written() {
    let folder = Folder::new();
    let disk = local(&folder);
    disk.put("a/b.txt", "x").await.unwrap();
    // Only the file is in the folder: no partial file is left behind.
    let names: Vec<_> = std::fs::read_dir(folder.0.join("a"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["b.txt"]);
    // A partial file someone left is not listed, and does not stop a write.
    std::fs::write(folder.0.join("a/.upload.1.1.part"), "half").unwrap();
    disk.put("a/c.txt", "y").await.unwrap();
    assert_eq!(disk.list("").await.unwrap(), ["a/b.txt", "a/c.txt"]);
    // A folder where a file goes, and a file where a folder goes, are errors.
    assert!(disk.put("a", "x").await.is_err());
    assert!(disk.put("a/b.txt/inside", "x").await.is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_cannot_lead_out_of_a_local_disk() {
    let (outside, inside) = (Folder::new(), Folder::new());
    std::fs::create_dir_all(&outside.0).unwrap();
    std::fs::write(outside.0.join("secret.txt"), "secret").unwrap();
    let disk = local(&inside);
    disk.put("keep.txt", "ok").await.unwrap();
    std::os::unix::fs::symlink(outside.0.join("secret.txt"), inside.0.join("file.txt")).unwrap();
    std::os::unix::fs::symlink(&outside.0, inside.0.join("folder")).unwrap();

    assert!(disk.get("file.txt").await.is_err());
    assert!(disk.get("folder/secret.txt").await.is_err());
    assert!(disk.put("folder/new.txt", "x").await.is_err());
    assert!(!outside.0.join("new.txt").exists());
    // Links are not listed, and deleting one leaves what it led to.
    assert_eq!(disk.list("").await.unwrap(), ["keep.txt"]);
    assert!(disk.delete("file.txt").await.unwrap());
    assert!(outside.0.join("secret.txt").exists());
}

#[test]
fn urls_are_built_only_for_a_disk_that_has_one() {
    let disk = Disk::memory();
    assert_eq!(disk.url("a.png").unwrap(), None);
    let disk = disk.with_url("https://cdn.example.com/files/");
    assert_eq!(
        disk.url("avatars/my photo#1.png").unwrap().as_deref(),
        Some("https://cdn.example.com/files/avatars/my%20photo%231.png")
    );
}

#[test]
fn the_disks_come_from_the_settings() {
    let folder = Folder::new();
    let ok = config(&[
        ("storage.disks.main.driver", "local"),
        ("storage.disks.main.root", "app"),
        ("storage.disks.main.url", "/files"),
        ("storage.disks.scratch.driver", "memory"),
        ("storage.default", "scratch"),
    ]);
    let storage = Storage::from_config(&ok, Some(&folder.0)).unwrap();
    assert_eq!(storage.names(), ["main", "scratch"]);
    assert!(storage.default_disk().unwrap().describe().starts_with("memory"));
    assert!(storage.disk("main").unwrap().describe().contains("app"));
    assert_eq!(
        storage.disk("main").unwrap().url("a.txt").unwrap().as_deref(),
        Some("/files/a.txt")
    );
    assert!(storage.disk("nope").is_err());

    // One disk is the default without being said.
    let one = config(&[("storage.disks.only.driver", "memory")]);
    assert!(Storage::from_config(&one, None).unwrap().default_disk().is_ok());
    // None at all: nothing is the default.
    assert!(
        Storage::from_config(&Config::default(), None)
            .unwrap()
            .default_disk()
            .is_err()
    );

    for (settings, said) in [
        (vec![("storage.disks.a.driver", "s3")], "not built"),
        (vec![("storage.disks.a.driver", "ftp")], "ftp"),
        (vec![("storage.disks.a.root", "x")], "say local or memory"),
        (vec![("storage.disks.a.driver", "local")], "which folder"),
        (vec![("storage.disks.A.driver", "memory")], "lowercase"),
        (
            vec![("storage.disks.a.driver", "memory"), ("storage.default", "b")],
            "no such disk",
        ),
        (
            vec![("storage.disks.a.driver", "local"), ("storage.disks.a.root", "../out")],
            "cannot hold",
        ),
    ] {
        let error = Storage::from_config(&config(&settings), Some(&folder.0))
            .unwrap_err()
            .to_string();
        assert!(error.contains(said), "{error}");
    }
    // A relative folder needs something to be relative to.
    let relative = config(&[("storage.disks.a.driver", "local"), ("storage.disks.a.root", "app")]);
    assert!(Storage::from_config(&relative, None).is_err());
}
