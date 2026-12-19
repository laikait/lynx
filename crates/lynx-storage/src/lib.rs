//! Files kept somewhere the application chooses, by name. Code asks a [`Disk`]
//! for `avatars/ab12.png`; `config/storage.toml` says whether that is a folder
//! (`local`), this process's memory (`memory`), or an S3 bucket (`s3`).
//!
//! A path is always relative to the disk, written with `/`, and made of plain
//! names: no `.` or `..`, nothing starting with a dot, none of the characters
//! Windows refuses. A path that is not is an error before any driver sees it,
//! so no driver has to defend itself against one.

mod local;
mod memory;
mod s3;
mod stream;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use lynx_client::Client;
use lynx_core::{BoxFuture, Config, Error, Result};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};

pub use local::LocalDriver;
pub use memory::MemoryDriver;
pub use s3::{MAX_URL_LIFETIME, S3Driver, S3Settings, media_type};
pub use stream::{CHUNK, Reader, Sink, Source, Writer};

const MAX_PATH: usize = 1024;
const MAX_SEGMENT: usize = 255;
/// The most files one `list` returns: past that it is an error, so that a
/// folder of millions cannot fill the memory. Ask for a longer prefix.
pub const MAX_LISTED: usize = 10_000;
const DEFAULT_MAX_BYTES: u64 = 256 * 1024 * 1024;
const DEFAULT_MEMORY_BYTES: u64 = 64 * 1024 * 1024;
// Names Windows keeps for devices, with or without an extension.
const RESERVED: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8", "com9", "lpt1", "lpt2",
    "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];
const URL_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}');

// Where `Disk::check` keeps its file, so that it lists that folder and not the whole disk.
const CHECK_FOLDER: &str = "lynx-check";

/// Where files really are. A driver is handed paths [`Disk`] has already
/// checked, so it only has to keep, find and remove.
pub trait Driver: Send + Sync {
    /// Says where it is, for a person reading a log.
    fn describe(&self) -> String;

    /// Replaces what is there. A reader never finds the file half written.
    fn put<'a>(&'a self, path: &'a str, content: Bytes) -> BoxFuture<'a, Result<()>>;

    fn get<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Option<Bytes>>>;

    /// The size of a file, or `None` if there is none.
    fn size<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Option<u64>>>;

    /// Whether there was a file.
    fn delete<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<bool>>;

    /// Every file below `prefix` (`""` for all), sorted, as full paths. More
    /// than [`MAX_LISTED`] is an error.
    fn list<'a>(&'a self, prefix: &'a str) -> BoxFuture<'a, Result<Vec<String>>>;

    /// Whether other instances of the application see what is kept here.
    fn shared(&self) -> bool;

    /// An address that fetches the file without credentials for `lifetime`, if
    /// the place the files are in can make one. `None` by default.
    fn temporary_url(&self, path: &str, lifetime: Duration) -> Result<Option<String>> {
        let _ = (path, lifetime);
        Ok(None)
    }

    /// Whether [`Driver::open`] and [`Driver::create`] work piece by piece. If
    /// not, [`Disk`] holds the whole file in memory for them (up to `max_bytes`).
    fn streams(&self) -> bool {
        false
    }

    /// The file to read a piece at a time, or `None` if there is none. Only
    /// called when [`Driver::streams`] says so.
    fn open<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Option<Box<dyn Source>>>> {
        let _ = path;
        Box::pin(async { Err(Error::internal("this driver does not stream")) })
    }

    /// A file to write a piece at a time. Only called when [`Driver::streams`] says so.
    fn create<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Box<dyn Sink>>> {
        let _ = path;
        Box::pin(async { Err(Error::internal("this driver does not stream")) })
    }

    /// Whether the files are in a folder of this server, so that only this
    /// application can hand out an address for one. False by default.
    fn local(&self) -> bool {
        false
    }
}

/// Makes the address of a file: the disk's name, the path, how long it lasts.
type Linker = dyn Fn(&str, &str, Duration) -> Result<String> + Send + Sync;
/// A [`Linker`] with the disk's name filled in.
type DiskLinker = dyn Fn(&str, Duration) -> Result<String> + Send + Sync;

/// A handle on one disk. Cheap to clone; clones are the same disk.
#[derive(Clone)]
pub struct Disk {
    driver: Arc<dyn Driver>,
    url: Option<String>,
    max_bytes: u64,
    links: Option<Arc<DiskLinker>>,
}

impl std::fmt::Debug for Disk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Disk").field("at", &self.driver.describe()).finish()
    }
}

fn shown(path: &str) -> String {
    path.chars().take(40).collect()
}

fn bad_path(path: &str, why: &str) -> Error {
    Error::internal(format!("\"{}\" is not a storage path: {why}", shown(path)))
}

/// The path as it is kept, or why it cannot be. `allow_empty` is for a prefix.
fn clean(path: &str, allow_empty: bool) -> Result<&str> {
    if path.is_empty() {
        return if allow_empty {
            Ok(path)
        } else {
            Err(bad_path(path, "it is empty"))
        };
    }
    if path.len() > MAX_PATH {
        return Err(bad_path(path, "it is too long"));
    }
    for segment in path.split('/') {
        if segment.is_empty() {
            return Err(bad_path(path, "it has an empty name in it, or begins or ends with /"));
        }
        if segment.len() > MAX_SEGMENT {
            return Err(bad_path(path, "a name in it is too long"));
        }
        if segment.starts_with('.') {
            return Err(bad_path(path, "no name may begin with a dot"));
        }
        if segment.ends_with(' ') {
            return Err(bad_path(path, "no name may end with a space"));
        }
        if segment
            .chars()
            .any(|c| c.is_control() || matches!(c, '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*'))
        {
            return Err(bad_path(
                path,
                "it has a character that some systems refuse: \\ : < > \" | ? * or a control character",
            ));
        }
        let stem = segment.split('.').next().unwrap_or_default().to_ascii_lowercase();
        if RESERVED.contains(&stem.as_str()) {
            return Err(bad_path(path, "a name in it is one Windows keeps for a device"));
        }
    }
    Ok(path)
}

impl Disk {
    pub fn new(driver: Arc<dyn Driver>) -> Self {
        Self {
            driver,
            url: None,
            max_bytes: DEFAULT_MAX_BYTES,
            links: None,
        }
    }

    /// A disk that keeps its files in this process, for tests. Up to 64 MiB.
    pub fn memory() -> Self {
        Self::new(Arc::new(MemoryDriver::new(DEFAULT_MEMORY_BYTES)))
    }

    /// Where the files can be fetched from by a browser, if something else
    /// serves them. This framework does not.
    pub fn with_url(mut self, base: impl Into<String>) -> Self {
        self.url = Some(base.into().trim_end_matches('/').to_owned());
        self
    }

    /// How [`Disk::temporary_url`] makes an address when the place the files are
    /// in cannot: something that serves them and checks the address.
    pub fn with_links(mut self, links: Arc<DiskLinker>) -> Self {
        self.links = Some(links);
        self
    }

    /// The most bytes of one file, to write or to read. Default 256 MiB.
    pub fn with_max_bytes(mut self, bytes: u64) -> Self {
        self.max_bytes = bytes;
        self
    }

    pub fn describe(&self) -> String {
        self.driver.describe()
    }

    /// Writes a small file, reads it back, looks for it in a list and deletes it,
    /// saying each step before it is taken, so that a failure shows which one:
    /// a way to prove a disk's settings and credentials. The file is deleted
    /// whatever went wrong.
    pub async fn check(&self, mut step: impl FnMut(&str)) -> Result<()> {
        const CONTENT: &str = "LYNX storage check";
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = format!("{CHECK_FOLDER}/{}-{nanos}.txt", std::process::id());
        step(&format!("write {path}"));
        self.put(&path, CONTENT).await?;
        let result = self.check_written(&path, CONTENT, &mut step).await;
        if result.is_err() {
            let _ = self.delete(&path).await;
        }
        result?;
        step("delete");
        if !self.delete(&path).await? {
            return Err(Error::internal("the file written was gone before it was deleted"));
        }
        if self.exists(&path).await? {
            return Err(Error::internal("the file is still there after it was deleted"));
        }
        Ok(())
    }

    async fn check_written(&self, path: &str, content: &str, step: &mut impl FnMut(&str)) -> Result<()> {
        step("read");
        if self.get_text(path).await?.as_deref() != Some(content) {
            return Err(Error::internal("what was read is not what was written"));
        }
        step("size");
        if self.size(path).await? != Some(content.len() as u64) {
            return Err(Error::internal("the size is not that of what was written"));
        }
        step("list");
        if !self.list(CHECK_FOLDER).await?.iter().any(|file| file == path) {
            return Err(Error::internal("the file written is not in the list"));
        }
        Ok(())
    }

    /// Whether other instances of the application see what is kept here.
    pub fn shared(&self) -> bool {
        self.driver.shared()
    }

    pub async fn put(&self, path: &str, content: impl Into<Bytes>) -> Result<()> {
        let path = clean(path, false)?;
        let content = content.into();
        if content.len() as u64 > self.max_bytes {
            return Err(Error::internal(format!(
                "\"{}\" is {} bytes; a disk keeps files of {} at most",
                shown(path),
                content.len(),
                self.max_bytes
            )));
        }
        self.driver.put(path, content).await
    }

    pub async fn get(&self, path: &str) -> Result<Option<Bytes>> {
        let path = clean(path, false)?;
        self.driver.get(path).await
    }

    /// The contents as text, or `None` if there is no file. A file that is not
    /// UTF-8 is an error.
    pub async fn get_text(&self, path: &str) -> Result<Option<String>> {
        match self.get(path).await? {
            None => Ok(None),
            Some(bytes) => String::from_utf8(bytes.to_vec())
                .map(Some)
                .map_err(|_| Error::internal(format!("\"{}\" is not text", shown(path)))),
        }
    }

    pub async fn exists(&self, path: &str) -> Result<bool> {
        Ok(self.size(path).await?.is_some())
    }

    pub async fn size(&self, path: &str) -> Result<Option<u64>> {
        let path = clean(path, false)?;
        self.driver.size(path).await
    }

    /// Whether there was a file. Deleting what is not there is not an error.
    pub async fn delete(&self, path: &str) -> Result<bool> {
        let path = clean(path, false)?;
        self.driver.delete(path).await
    }

    /// Every file below `prefix`, as full paths, sorted. `""` lists the disk.
    pub async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let prefix = clean(prefix, true)?;
        self.driver.list(prefix).await
    }

    /// Copies a file. `false` if there was none to copy. On a disk that streams
    /// (a folder, S3) a file of any size is copied a piece at a time; on another
    /// it goes through memory, up to `max_bytes`.
    pub async fn copy(&self, from: &str, to: &str) -> Result<bool> {
        let (from, to) = (clean(from, false)?, clean(to, false)?);
        if !self.driver.streams() {
            return match self.get(from).await? {
                Some(content) => self.put(to, content).await.map(|()| true),
                None => Ok(false),
            };
        }
        let Some(mut reader) = self.reader(from).await? else {
            return Ok(false);
        };
        let mut writer = self.writer(to).await?;
        loop {
            match reader.next().await {
                Ok(Some(piece)) => {
                    if let Err(error) = writer.write(piece).await {
                        let _ = writer.abort().await;
                        return Err(error);
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    let _ = writer.abort().await;
                    return Err(error);
                }
            }
        }
        writer.finish().await.map(|_| true)
    }

    /// A file to read a piece at a time, or `None` if there is none. A file of
    /// any size can be read this way: `max_bytes` does not apply. On a disk that
    /// cannot stream (memory) the pieces come from the file held in memory.
    pub async fn reader(&self, path: &str) -> Result<Option<Reader>> {
        let path = clean(path, false)?;
        if self.driver.streams() {
            return Ok(self.driver.open(path).await?.map(Reader::new));
        }
        Ok(self
            .driver
            .get(path)
            .await?
            .map(|content| Reader::new(Box::new(stream::Whole::new(content)))))
    }

    /// A file to write a piece at a time, of any size: `max_bytes` does not
    /// apply, the disk's room does. Nothing shows at `path` until
    /// [`Writer::finish`], which replaces what was there; a writer dropped or
    /// aborted before it leaves the disk as it was. A disk that cannot stream
    /// (memory) gathers the pieces in memory, up to `max_bytes`.
    pub async fn writer(&self, path: &str) -> Result<Writer> {
        let path = clean(path, false)?;
        if self.driver.streams() {
            return Ok(Writer::new(self.driver.create(path).await?));
        }
        Ok(Writer::new(Box::new(stream::Gathered {
            driver: self.driver.clone(),
            path: path.to_owned(),
            content: bytes::BytesMut::new(),
            most: self.max_bytes,
        })))
    }

    /// The address of a file, if the disk was given one (`url` in its
    /// settings): the base, then the path with what a URL cannot hold encoded.
    pub fn url(&self, path: &str) -> Result<Option<String>> {
        let path = clean(path, false)?;
        Ok(self
            .url
            .as_ref()
            .map(|base| format!("{base}/{}", utf8_percent_encode(path, URL_SET))))
    }

    /// An address a browser can fetch a private file from until `lifetime` has
    /// passed, made by the place the files are in: an S3 bucket can, a folder
    /// or memory cannot, and say `None`. Anyone who has the address can fetch
    /// the file until then, so keep the lifetime short. At most 7 days.
    pub fn temporary_url(&self, path: &str, lifetime: Duration) -> Result<Option<String>> {
        let path = clean(path, false)?;
        if lifetime.as_secs() == 0 || lifetime > MAX_URL_LIFETIME {
            return Err(Error::internal("a temporary address lasts from one second to 7 days"));
        }
        if let Some(url) = self.driver.temporary_url(path, lifetime)? {
            return Ok(Some(url));
        }
        match &self.links {
            Some(links) => links(path, lifetime).map(Some),
            None => Ok(None),
        }
    }
}

/// The disks of `config/storage.toml`, by name.
#[derive(Clone, Debug, Default)]
pub struct Storage {
    disks: BTreeMap<String, Disk>,
    default: Option<String>,
}

impl Storage {
    /// Reads `storage.default` and `storage.disks.<name>`. A relative `root` of
    /// a local disk is below `folder`: without one, it is a boot error. An S3
    /// disk sends its requests with `client`.
    pub fn from_config(config: &Config, folder: Option<&Path>, client: &Client) -> Result<Self> {
        let names: Vec<String> = config
            .get("storage.disks")
            .and_then(serde_json::Value::as_object)
            .map(|disks| disks.keys().cloned().collect())
            .unwrap_or_default();
        let mut disks = BTreeMap::new();
        for name in names {
            let valid = !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'));
            if !valid {
                return Err(Error::boot(format!(
                    "storage.disks.{name}: a name is lowercase letters, digits, - and _"
                )));
            }
            let key = |setting: &str| format!("storage.disks.{name}.{setting}");
            let max_bytes = config.u64(&key("max_bytes"), DEFAULT_MAX_BYTES).max(1);
            let mut disk = match config.str(&key("driver")).unwrap_or_default() {
                "local" => {
                    let root = config
                        .str(&key("root"))
                        .filter(|root| !root.is_empty())
                        .ok_or_else(|| Error::boot(format!("{}: say which folder", key("root"))))?;
                    Disk::new(Arc::new(
                        LocalDriver::new(resolve(&key("root"), root, folder)?)?.with_max_bytes(max_bytes),
                    ))
                }
                "memory" => Disk::new(Arc::new(MemoryDriver::new(
                    config.u64(&key("capacity"), DEFAULT_MEMORY_BYTES).max(1),
                ))),
                "s3" => {
                    let text = |setting: &str| config.str(&key(setting)).unwrap_or_default().to_owned();
                    let settings = S3Settings {
                        bucket: text("bucket"),
                        region: config.str(&key("region")).unwrap_or("us-east-1").to_owned(),
                        endpoint: text("endpoint"),
                        access_key: text("key"),
                        secret_key: text("secret"),
                        session_token: config.str(&key("token")).filter(|t| !t.is_empty()).map(str::to_owned),
                        path_style: config.bool(&key("path_style"), !text("endpoint").is_empty()),
                        root: text("root"),
                    };
                    let driver = S3Driver::new(client, settings)
                        .map_err(|e| Error::boot(format!("storage.disks.{name}: {e}")))?
                        .with_max_bytes(max_bytes)
                        .with_timeout(Duration::from_secs(config.u64(&key("timeout"), 300).max(1)));
                    Disk::new(Arc::new(driver))
                }
                "" => return Err(Error::boot(format!("{}: say local, memory or s3", key("driver")))),
                other => {
                    return Err(Error::boot(format!(
                        "{} is \"{other}\": it can be local, memory or s3",
                        key("driver")
                    )));
                }
            }
            .with_max_bytes(max_bytes);
            if let Some(url) = config.str(&key("url")).filter(|url| !url.is_empty()) {
                disk = disk.with_url(url);
            }
            disks.insert(name, disk);
        }
        let default = match config.str("storage.default").filter(|name| !name.is_empty()) {
            Some(name) if !disks.contains_key(name) => {
                return Err(Error::boot(format!(
                    "storage.default is \"{name}\", and there is no such disk in storage.disks"
                )));
            }
            Some(name) => Some(name.to_owned()),
            None => (disks.len() == 1).then(|| disks.keys().next().cloned()).flatten(),
        };
        Ok(Self { disks, default })
    }

    /// A storage of these disks, the first being the default.
    pub fn of(disks: impl IntoIterator<Item = (String, Disk)>) -> Self {
        let disks: BTreeMap<String, Disk> = disks.into_iter().collect();
        let default = disks.keys().next().cloned();
        Self { disks, default }
    }

    pub fn disk(&self, name: &str) -> Result<Disk> {
        self.disks
            .get(name)
            .cloned()
            .ok_or_else(|| Error::internal(format!("there is no storage disk named \"{}\"", shown(name))))
    }

    pub fn default_disk(&self) -> Result<Disk> {
        match &self.default {
            Some(name) => self.disk(name),
            None => Err(Error::internal(
                "no storage disk is the default: set storage.default in config/storage.toml",
            )),
        }
    }

    /// Lets every disk that is a folder on this server make signed temporary
    /// addresses with `link(disk, path, lifetime)`. Something has to serve and
    /// check them: the engine's `storage.temporary_path` route.
    pub fn with_local_links(
        mut self,
        link: impl Fn(&str, &str, Duration) -> Result<String> + Send + Sync + 'static,
    ) -> Self {
        let link: Arc<Linker> = Arc::new(link);
        for (name, disk) in &mut self.disks {
            if disk.driver.local() {
                let (name, link) = (name.clone(), link.clone());
                disk.links = Some(Arc::new(move |path, lifetime| link(&name, path, lifetime)));
            }
        }
        self
    }

    pub fn names(&self) -> Vec<String> {
        self.disks.keys().cloned().collect()
    }

    /// The name of the default disk, if there is one.
    pub fn default_name(&self) -> Option<&str> {
        self.default.as_deref()
    }
}

fn resolve(key: &str, root: &str, folder: Option<&Path>) -> Result<PathBuf> {
    let root = Path::new(root);
    if root.is_absolute() {
        return Ok(root.to_owned());
    }
    let folder =
        folder.ok_or_else(|| Error::boot(format!("{key} is relative, and this application has no storage folder")))?;
    if root
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(Error::boot(format!(
            "{key} is relative, so it cannot hold . or ..: write a path from the storage folder, or an absolute one"
        )));
    }
    Ok(folder.join(root))
}

#[cfg(test)]
mod tests;
