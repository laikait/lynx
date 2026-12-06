//! Storage disks through a booted application, and uploads kept on one.

use lynx::{Config, Engine, Storage, UploadPolicy, UploadedFile};

fn folder(name: &str) -> std::path::PathBuf {
    let folder = std::env::temp_dir().join(format!("lynx-app-storage-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    folder
}

fn boot(config: Config, storage: Option<&std::path::Path>) -> lynx::Result<lynx::Booted> {
    let mut config = config;
    config.set("database.connections.default.url", "sqlite::memory:");
    let engine = Engine::new(config, "no-such-directory");
    match storage {
        Some(folder) => engine.storage(folder),
        None => engine,
    }
    .boot()
}

fn png() -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    bytes.extend(4u32.to_be_bytes());
    bytes.extend(4u32.to_be_bytes());
    bytes.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
    bytes
}

#[tokio::test]
async fn disks_are_what_the_settings_say_and_uploads_are_kept_on_them() {
    let root = folder("disks");
    let mut config = Config::default();
    config.set("storage.disks.local.driver", "local");
    config.set("storage.disks.local.root", "app");
    config.set("storage.disks.scratch.driver", "memory");
    config.set("storage.default", "local");
    let booted = boot(config, Some(&root)).unwrap();
    let storage = booted.services.get::<Storage>().unwrap();

    let disk = storage.default_disk().unwrap();
    let file = UploadedFile::new("../../avatar.png", Some("image/png"), png());
    let path = UploadPolicy::images().store_on(&file, &disk, "avatars").await.unwrap();
    // A name of the application's own, not the sender's.
    assert!(
        path.starts_with("avatars/") && path.ends_with(".png") && !path.contains("avatar.png"),
        "{path}"
    );
    assert_eq!(disk.get(&path).await.unwrap().unwrap().as_ref(), png().as_slice());
    assert!(root.join("app").join(&path).is_file());
    assert!(storage.disk("scratch").unwrap().list("").await.unwrap().is_empty());

    // A file that is refused is stored nowhere.
    let bad = UploadedFile::new("a.png", None, b"<?php".to_vec());
    assert!(UploadPolicy::images().store_on(&bad, &disk, "avatars").await.is_err());
    assert_eq!(disk.list("").await.unwrap(), [path]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_mistake_in_the_settings_stops_the_boot() {
    let mut config = Config::default();
    config.set("storage.disks.local.driver", "local");
    config.set("storage.disks.local.root", "app");
    // A relative folder with nothing to be below.
    assert!(boot(config, None).is_err());

    let mut config = Config::default();
    config.set("storage.disks.a.driver", "s3");
    assert!(boot(config, None).is_err());
}
